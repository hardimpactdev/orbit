//! Switches one node between legacy and strict access.
//!
//! - The Operation is recorded when somebody asks ([`request`]), and does everything else in its turn of the node's firewall queue.
//!   From its record on, a switch to strict access holds up every Operation that is about to use a path to the node
//!   ([`super::super::paths`]): none of them writes by the legacy table that is about to go.
//! - A node that is not ready for strict access is refused before anything changes ([`refusal`]): when somebody asks, when the
//!   Operation has its turn, and in the transaction that numbers the snapshot.
//! - The row of a node has the access that the node confirmed. What the Operation asks for instead is a [`Switch`]: it is saved with
//!   its number in one transaction ([`Queue::reserve`]), and the row changes only once the node says that it confirmed it.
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

use orbit_extension::Refusal;
use orbit_proto::firewall::switch::{Failure, NOT_STARTED, Phase, Progress};
use orbit_proto::firewall::{BootUnitState, FirewallState, PolicyMode, Unconfirmed};
use orbit_proto::rpc::{CancelOrder, CancelOrderReply};
use orbit_proto::{ActionResult, FIREWALL_ACCESS_CAPABILITY};

use super::super::{exposures, preview};
use super::*;
use crate::db::Operation;
use crate::db::firewall::{Given, Switch, Switched};
use crate::operations::{interrupt, kinds};

/// The node has yet to say what became of a switch, so nothing else is sent to it.
pub const UNSETTLED: &str = "firewall.switch_unsettled";
/// The node's agent lacks something that the switch needs, or does not say which access it confirmed.
pub const UNSUPPORTED: &str = "firewall.access_unsupported";
/// `ufw` decides on this node, so strict access would have no effect.
pub const UFW_ACTIVE: &str = "firewall.ufw_active";
/// The node does not hold what its records and facts ask for, so nobody knows what strict access would begin from.
pub const OUT_OF_SYNC: &str = "firewall.out_of_sync";
/// An operator rule failed, or has yet to reach the node or to leave it.
pub const RULES_UNFINISHED: &str = "firewall.rules_unfinished";
/// A side of an Instance may use a websocket listener of this node, and no record tells.
pub const LISTENER_UNRESOLVED: &str = "firewall.listener_unresolved";
/// Nothing tells which access the node confirmed.
pub const UNKNOWN: &str = "firewall.access_unknown";
/// Another change of the node's firewall runs.
const BUSY: &str = "firewall.busy";
/// Another firewall Operation of the node runs.
const TARGET_BUSY: &str = "operation.target_busy";

/// Where an open switch is, by a report that the node answered after its order went out.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    /// The node confirmed it.
    Confirmed,
    /// The node has what it had before, for this reason.
    Reverted(Failure),
    /// Nobody can tell yet, for this reason. With `unheard` the node knows nothing of the order, and has what it had before.
    Open { why: &'static str, unheard: bool },
}

/// Reads `report` for `switch`. It ends one only when the node says so of this very order and snapshot, nothing in the report
/// speaks against it, and the node holds what fits: which snapshot it holds alone proves nothing. An agent that `tells` its
/// access also keeps what became of the order.
fn standing(switch: &Switch, report: &Report, tells: bool) -> Standing {
    let open = |why| Standing::Open {
        why,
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
                why: "it says nothing about the order",
                unheard: switch.sent && is_former,
            };
        }
        let refused = switch.refused.clone();
        return Standing::Reverted(refused.unwrap_or_else(|| Failure {
            code: interrupt::CODE.into(),
            reason: format!(
                "{}: the switch ended before its order went out",
                interrupt::CODE
            ),
        }));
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

/// What `report` says of the order of `switch`.
fn about<'a>(switch: &Switch, report: &'a Report) -> Option<&'a Progress> {
    let told = report.switch.as_ref();
    told.filter(|told| told.order == switch.order)
}

/// Whether another switch can take the place of the `open` one, whose Operation is over: the node is at rest, says which access it
/// has, holds one of the two snapshots, and knows nothing of the order. The next number then comes after both of them, and what the
/// node holds is what the other one begins from ([`fdb::reserve_switch`]). What it does know of the order is still to settle that
/// one.
fn gives_way(open: &Switch, report: &Report) -> bool {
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
        format_args!("node {node} has yet to say what became of the switch of its access: {why}"),
    )
}

/// Whether the agent of `node` says which access it confirmed and what became of a switch.
pub(super) fn tells(state: &AppState, node: &str) -> bool {
    let known = state.node_states.known_roles(node);
    known.supports(FIREWALL_ACCESS_CAPABILITY)
}

/// Why `node` cannot be given `access`, by the records and what the node last said of itself. None when nothing speaks against it.
/// Asks nobody and changes nothing, so it also runs inside a transaction.
///
/// Legacy access needs an agent that is there and can switch, and nothing else: it is the way out of whatever else is wrong. A node
/// that is strict already is not judged again.
///
/// # Errors
///
/// When the records do not read.
pub async fn refusal(
    state: &AppState,
    node: &db::Node,
    access: Access,
) -> db::Result<Option<Refusal>> {
    let name = &node.name;
    let refuse = |code, why: String| Ok(Some(Refusal::conflict(code, why)));
    if !state.presence.is_online(name) {
        return refuse("node.offline", format!("node {name} is offline"));
    }
    let known = state.node_states.known_roles(name);
    let grants = (access == Access::Strict).then_some(FIREWALL_GRANTS_CAPABILITY);
    let missing: Vec<&str> = [
        FIREWALL_SNAPSHOT_CAPABILITY,
        FIREWALL_STRICT_CAPABILITY,
        FIREWALL_ACCESS_CAPABILITY,
    ]
    .into_iter()
    .chain(grants)
    .filter(|capability| !known.supports(capability))
    .collect();
    if !node.agent || node.platform != "linux" {
        return refuse(UNSUPPORTED, format!("node {name} runs no Linux agent"));
    }
    if !missing.is_empty() {
        return refuse(
            UNSUPPORTED,
            format!(
                "the agent of node {name} cannot switch its access: it lacks {}; update it first",
                missing.join(", ")
            ),
        );
    }
    let numbered = &node.firewall;
    let is_strict = numbered.access == Access::Strict && numbered.switch.is_none();
    if access == Access::Legacy || is_strict {
        return Ok(None);
    }
    let told = state.node_states.latest(name);
    let Some(told) = told.and_then(|report| report.firewall) else {
        return refuse(
            UNSUPPORTED,
            format!("node {name} has yet to report its firewall"),
        );
    };
    if let Some((code, why)) = unready(&told) {
        return refuse(code, format!("node {name} cannot get strict access: {why}"));
    }
    if numbered.conflict {
        return refuse(REVISION_CONFLICT, conflict(name).message().to_owned());
    }
    if numbered.change.is_some() {
        return refuse(
            BUSY,
            format!("node {name} has yet to say what became of an earlier rule change"),
        );
    }
    let rules = fdb::list(Some(name)).await?;
    let unfinished =
        |rule: &&fdb::Rule| rule.status != fdb::status::ACTIVE || rule.held != Some(true);
    let unfinished: Vec<i64> = rules
        .iter()
        .filter(unfinished)
        .map(|rule| rule.id)
        .collect();
    if !unfinished.is_empty() {
        let ids: Vec<String> = unfinished.iter().map(i64::to_string).collect();
        let why = format!(
            "node {name} has firewall rules that failed or are not finished: {}; create each again or remove it",
            ids.join(", ")
        );
        let refusal = Refusal::conflict(RULES_UNFINISHED, why);
        return Ok(Some(refusal.with_details(json!({"rule_ids": unfinished}))));
    }
    let unresolved = exposures::unresolved_on(node).await?;
    if !unresolved.is_empty() {
        let sides = unresolved.iter().map(|side| {
            format!(
                "Instance {} ({} side, on node {})",
                side.instance_id, side.side, side.consumer
            )
        });
        let why = format!(
            "nobody can tell whether these use the websocket listener of node {name}: {}; deploy each Instance, or change its attachments, to settle it",
            sides.collect::<Vec<_>>().join(", ")
        );
        let refusal = Refusal::conflict(LISTENER_UNRESOLVED, why);
        let sides = preview::unresolved(&unresolved);
        return Ok(Some(
            refusal.with_details(json!({"unresolved_listeners": sides})),
        ));
    }
    Ok(None)
}

/// What in the node's own report speaks against strict access: a table that nobody would load at the next boot, that `ufw` overrules,
/// or that is not the one its facts ask for.
fn unready(told: &FirewallState) -> Option<(&'static str, &'static str)> {
    if [Some(told.mode), told.detected_mode].contains(&Some(PolicyMode::Coexist)) {
        return Some((
            UFW_ACTIVE,
            "ufw decides there, and Orbit's table only adds to it",
        ));
    }
    if told.access.is_none() {
        return Some((UNSUPPORTED, "it does not say which access it confirmed"));
    }
    let boot = told.boot.as_ref();
    match boot.map_or(BootUnitState::Missing, |unit| unit.state) {
        BootUnitState::Enabled => {}
        BootUnitState::Disabled => {
            return Some((
                "firewall.boot_unit_disabled",
                "the unit that loads its firewall before the network starts is off",
            ));
        }
        BootUnitState::Missing => {
            return Some((
                "firewall.boot_unit_missing",
                "the unit that loads its firewall before the network starts is missing",
            ));
        }
        BootUnitState::Unknown => {
            return Some((
                "firewall.boot_unit_unknown",
                "it cannot tell whether its firewall is loaded before the network starts",
            ));
        }
    }
    if boot.is_some_and(|unit| unit.failure.is_some()) {
        return Some((
            "firewall.boot_unit_failed",
            "the unit that loads its firewall failed at the last boot",
        ));
    }
    match told.unconfirmed {
        Some(Unconfirmed::Waiting | Unconfirmed::Untried) => {
            return Some((BUSY, "a changed table of it has yet to be confirmed"));
        }
        Some(Unconfirmed::Reverted) => {
            return Some((
                OUT_OF_SYNC,
                "it put a changed table back; converge the node first",
            ));
        }
        None => {}
    }
    (told.in_sync != Some(true) || told.detected_mode.is_none()).then_some((
        OUT_OF_SYNC,
        "its live table is not the one it confirmed; converge the node first",
    ))
}

/// Whether the node said that it holds what the Hub numbered last, and nothing marked that since.
fn holds_wanted(state: &AppState, node: &db::Node) -> bool {
    let numbered = &node.firewall;
    let told = state.node_states.latest(&node.name);
    let applied = told.and_then(|report| report.firewall?.applied);
    let took = state.firewall_attempts.took(&node.name);
    numbered.wanted.is_some() && !numbered.stale && [applied, took].contains(&numbered.wanted)
}

/// Records that `node` is to have `access`, and starts the Operation that carries it out in its turn of the node's firewall queue.
/// Nothing of the firewall changes before that turn.
///
/// The Operation succeeds without an order when the node has the access already. Otherwise the node first gets everything else that
/// the Hub wants, so the switch changes nothing but the access.
///
/// A switch can still be open whose Operation is over, because somebody cancelled it. It is settled first when the node can say
/// what became of it. Otherwise this one takes its place in one write, also when it asks for the access that the node has:
/// the node then confirms that one by a number of its own. Until that write the open one stays as it is.
///
/// Answers the [`refusal`] instead, and for strict access also [`OUT_OF_SYNC`] while the node does not hold what the Hub numbered
/// last. `operation.target_busy` is for one that has another firewall Operation.
///
/// # Errors
///
/// When the records do not read or write.
pub async fn request(
    state: &AppState,
    node: &str,
    access: Access,
) -> db::Result<Result<Operation, Refusal>> {
    let recorded = db::transaction(async |_| {
        let Some(record) = db::get_node(node).await? else {
            let why = format!("node {node} not found");
            return Ok(Err(Refusal::new(404, "node.not_found", why)));
        };
        if fdb::change_running(node).await? {
            let why = busy(node).message().to_owned();
            return Ok(Err(Refusal::conflict(TARGET_BUSY, why)));
        }
        if let Some(refusal) = refusal(state, &record, access).await? {
            return Ok(Err(refusal));
        }
        let settled = record.firewall.switch.is_none();
        let begins = access == Access::Strict && record.firewall.access == Access::Legacy;
        if begins && settled && !holds_wanted(state, &record) {
            let why = format!("node {node} has yet to apply the firewall that the Hub wants now");
            return Ok(Err(Refusal::conflict(OUT_OF_SYNC, why)));
        }
        let input = json!({"access": access});
        operations::record(node, kinds::firewall::ACCESS, input)
            .await
            .map(Ok)
    });
    let operation = match recorded.await? {
        Ok(operation) => operation,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let (id, node) = (operation.id, node.to_owned());
    operations::run(state, operation.clone(), move |state| async move {
        let ended = Box::pin(carry(&state, &node, id, access)).await;
        answer(&node, access, ended).await
    });
    Ok(Ok(operation))
}

/// Switches `node` to `access` for the recorded `operation`, in its turn of the node's firewall queue.
///
/// # Errors
///
/// - The code of the [`refusal`], [`OUT_OF_SYNC`] or `operation.target_busy`: nothing is reserved.
/// - [`REVISION_CONFLICT`]: the node holds something this Hub never sent it.
/// - [`UNSETTLED`], [`BUSY`]: another switch is open, and the node says too little for this one to take its place.
/// - Why the node did not take what the Hub wants already.
async fn carry(
    state: &AppState,
    node: &str,
    operation: Uuid,
    access: Access,
) -> Result<Switched, JobError> {
    let queue = Queue::enter(state, node).await?;
    match Box::pin(queue.reserve(operation, access)).await? {
        Reserved::Held(revision) => Ok(Switched::Confirmed(revision)),
        Reserved::Candidate(switch, snapshot) => queue.carry_out(*switch, *snapshot).await,
    }
}

/// What a switch begins with.
enum Reserved {
    /// The node has the access already, by this revision.
    Held(u64),
    /// The switch as it is on record, and its snapshot.
    Candidate(Box<Switch>, Box<Snapshot>),
}

fn refused(refusal: Refusal) -> JobError {
    let error = JobError::coded(refusal.code, refusal.message);
    match refusal.details {
        Some(details) => error.with_details(details),
        None => error,
    }
}

/// The job of a switch that a restart of the Hub cut off. It never sends the order again: what the node says became of it, now or
/// with its next report, settles it. One that had no number yet changed nothing, and ends as interrupted.
///
/// # Errors
///
/// Why the node does not have the access that was asked for, or a cancel while this waits.
pub async fn resume(state: AppState, operation: Operation) -> JobResult {
    let node = operation.node.as_str();
    let access = Access::deserialize(&operation.input["access"])
        .map_err(|_| "the switch of the firewall's access names none")?;
    if fdb::switched(operation.id).await.map_err(db_err)?.is_none()
        && let Err(error) = deliver(&state, node).await
    {
        tracing::warn!(%node, code = error.code(), %error, "could not settle an interrupted switch of the firewall's access yet");
    }
    let ended = settled(&state, node, operation.id).await;
    answer(node, access, ended).await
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
            return Ok(json!({"access": access, "revision": revision}));
        }
        Ok(Switched::Reverted(Failure { code, reason })) => {
            JobError::from_parts(reason, Some(code), None)
        }
        Err(error) => error,
    };
    let confirmed = db::get_node(node).await.map_err(db_err)?;
    let confirmed = confirmed.map(|record| record.firewall.access);
    // A refusal says more, such as the listeners in doubt.
    let mut details = error.details().cloned().unwrap_or_else(|| json!({}));
    details["access"] = json!(confirmed);
    details["requested"] = json!(access);
    Err(error.with_details(details))
}

fn busy(node: &str) -> JobError {
    JobError::coded(
        TARGET_BUSY,
        format_args!("another firewall Operation holds node {node}; retry after it ends"),
    )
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

impl Queue<'_> {
    /// Reserves a number for the switch of `operation` to `access`, once the node has everything else that the Hub wants.
    ///
    /// # Errors
    ///
    /// As [`carry`].
    async fn reserve(&self, operation: Uuid, access: Access) -> Result<Reserved, JobError> {
        let (state, node) = (self.state, self.node);
        // The start of the Hub can still be waiting for the node.
        require_online(state, node).await?;
        let record = self.record().await?;
        if let Some(refusal) = refusal(state, &record, access).await.map_err(db_err)? {
            return Err(refused(refusal));
        }
        match self.deliver(None).await {
            Ok(brought) if brought["skipped"] == REVISION_CONFLICT => return Err(conflict(node)),
            Ok(_) => {}
            // An open switch keeps everything else back. Whether this one can take its place is judged below.
            Err(error) if error.code() == UNSETTLED => {}
            Err(error) => return Err(error),
        }
        let report = self.ask().await?;
        let numbered = self.record().await?.firewall;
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
                if held != numbered.wanted {
                    return Err(JobError::coded(
                        REVISION_MISMATCH,
                        format_args!(
                            "node {node} does not hold the firewall revision the Hub sent it"
                        ),
                    ));
                }
                if let Some(held) = held
                    && report.access == Some(numbered.access)
                    && numbered.access == access
                {
                    return Ok(Reserved::Held(held.revision));
                }
                (held, report.access.filter(|held| *held == numbered.access))
            }
        };
        let (Some(former), Some(former_access)) = (former, former_access) else {
            return Err(unknown(node));
        };
        if access == Access::Strict && !report.in_sync {
            return Err(JobError::coded(
                OUT_OF_SYNC,
                format_args!("the live table of node {node} is not the one it confirmed"),
            ));
        }
        let (snapshot, recorded) = self.candidate(&numbered, access).await?;
        let switch = Switch {
            operation,
            order: format!("firewall-switch-{operation}"),
            access,
            candidate: Given {
                applied: snapshot.applied(),
                exposures: snapshot.strict_digest(),
                peer_addresses: self
                    .takes_addresses()
                    .then(|| snapshot.peer_addresses.clone()),
                sources: Some(wireguard_sources(&snapshot)),
                recorded,
            },
            former,
            former_access,
            sent: false,
            refused: None,
        };
        let reserved = db::transaction(async |_| {
            let now = db::get_node(node).await?;
            let Some(now) = now.filter(|now| now.firewall == numbered) else {
                return Ok(Err(busy(node)));
            };
            // A listener can have come into doubt since. From this number on only what the snapshot declares gets in.
            if let Some(refusal) = refusal(state, &now, access).await? {
                return Ok(Err(refused(refusal)));
            }
            fdb::reserve_switch(node, &switch, replaces).await?;
            Ok(Ok(()))
        });
        reserved.await.map_err(db_err)??;
        Ok(Reserved::Candidate(Box::new(switch), Box::new(snapshot)))
    }

    /// The snapshot that differs from what the node holds in the access alone, with the next number that nobody ever got.
    async fn candidate(
        &self,
        numbered: &fdb::Numbered,
        access: Access,
    ) -> Result<(Snapshot, Recorded), JobError> {
        let rules = fdb::list(Some(self.node)).await.map_err(db_err)?;
        let records = Records::load(self.state, None).await?;
        let records = records.with_access(self.node, access);
        let (mut snapshot, recorded) =
            content(self.state, self.node, &rules, None, None, Some(&records)).await?;
        snapshot.revision = next_revision(numbered, None);
        Ok((snapshot, recorded))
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
            match self.ask().await {
                Ok(report) => match self.settle_switch(&switch, &report).await {
                    Err(error) if error.code() != UNSETTLED => return Err(error),
                    Err(error) => tracing::warn!(%node, %error, "a switch of the firewall's access waits for the node's report"),
                    Ok(()) => {}
                },
                Err(error) => {
                    tracing::warn!(%node, %error, "a switch of the firewall's access waits for the node's report");
                }
            }
            Ok(())
        })
        .await?;
        // Whoever has the turn next can settle it.
        drop(self);
        settled(state, node, operation).await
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
        if matches!(standing, Standing::Open { unheard: true, .. }) && self.fence(&switch).await {
            let refused = Failure {
                code: interrupt::CODE.into(),
                reason: format!(
                    "{}: the order of the switch never reached the node",
                    interrupt::CODE
                ),
            };
            switch = self.refuse(switch, refused).await?;
            standing = self::standing(&switch, report, tells);
        }
        match standing {
            Standing::Confirmed => {
                fdb::confirm_switch(self.node, &switch)
                    .await
                    .map_err(db_err)?;
                let applied = Some(switch.candidate.applied);
                self.state.firewall_attempts.take(self.node, applied);
            }
            Standing::Reverted(failure) => {
                fdb::take_back_switch(self.node, &switch, redacted(failure))
                    .await
                    .map_err(db_err)?;
            }
            Standing::Open { why, .. } => return Err(unsettled(self.node, why)),
        }
        self.state.firewall_attempts.wake();
        Ok(())
    }

    /// Has the node promise that the order of `switch`, of which it knows nothing, never runs. Answers whether it did: one that
    /// began, or ended, is not promised.
    async fn fence(&self, switch: &Switch) -> bool {
        let order = CancelOrder {
            id: switch.order.clone(),
            kind: action::FIREWALL_APPLY.to_owned(),
        };
        matches!(
            call(self.state, self.node, &order).await,
            Ok(CancelOrderReply::Fenced)
        )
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
