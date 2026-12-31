//! Switches one node between legacy and strict access.
//!
//! - The row of a node has the access that the node confirmed. What somebody asks for instead is a [`Switch`]: it is saved with
//!   its Operation and its number in one transaction ([`start`]), and the row changes only once the node says that it confirmed
//!   it.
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
//! - One to strict access is announced before it waits for its turn ([`crate::locks::paths`]). From then until it is settled no
//!   Operation starts to use a path to the node ([`resolved`]), and its snapshot has the paths of those that did before.

use orbit_proto::firewall::PolicyMode;
use orbit_proto::firewall::switch::{Failure, NOT_STARTED, Phase, Progress};
use orbit_proto::rpc::{CancelOrder, CancelOrderReply};
use orbit_proto::{ActionResult, FIREWALL_ACCESS_CAPABILITY};

use super::*;
use crate::db::Operation;
use crate::db::firewall::{Given, Switch, Switched};
use crate::node_id::NodeId;
use crate::operations::{interrupt, kinds};

/// The node has yet to say what became of a switch, so nothing else is sent to it.
pub const UNSETTLED: &str = "firewall.switch_unsettled";
/// The node's agent does not say which access it confirmed, so it cannot be switched.
pub const UNSUPPORTED: &str = "firewall.access_unsupported";
/// `ufw` decides on this node, so strict access would have no effect.
pub const UNAVAILABLE: &str = "firewall.access_unavailable";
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

/// Records that `node` is to have `access` and starts the Operation that carries it out. None when the node has it already.
///
/// Before that the node gets everything else the Hub wants, so the switch changes nothing but the access. The Operation, the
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
/// - [`UNSUPPORTED`], [`UNAVAILABLE`], `node.offline` or `node.not_found`: the node cannot be switched.
/// - `operation.target_busy`: a rule change or another switch runs.
/// - [`REVISION_CONFLICT`]: the node holds something this Hub never sent it.
/// - [`UNSETTLED`], [`BUSY`]: another switch is open, and the node says too little for this one to take its place.
/// - Why the node did not take what the Hub wants already.
pub async fn start(
    state: &AppState,
    node: &str,
    access: Access,
) -> Result<Option<Operation>, JobError> {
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
    let known = state.node_states.known_roles(node);
    if !takes(state, &record)
        || !known.supports(FIREWALL_STRICT_CAPABILITY)
        || !known.supports(FIREWALL_ACCESS_CAPABILITY)
    {
        return Err(JobError::coded(
            UNSUPPORTED,
            format_args!("the agent of node {node} cannot switch its access; update it first"),
        ));
    }
    require_online(state, node)
        .await
        .map_err(|e| JobError::coded("node.offline", e))?;
    let mode = state.node_states.latest(node);
    let mode = mode.and_then(|report| report.firewall.map(|firewall| firewall.mode));
    if access == Access::Strict && mode == Some(PolicyMode::Coexist) {
        return Err(JobError::coded(
            UNAVAILABLE,
            format_args!("an external firewall decides on node {node}"),
        ));
    }
    if fdb::change_running(node).await.map_err(db_err)? {
        return Err(busy(node));
    }
    match queue.deliver(None).await {
        Ok(brought) if brought["skipped"] == REVISION_CONFLICT => return Err(conflict(node)),
        Ok(_) => {}
        // An open switch keeps everything else back. Whether this one can take its place is judged below.
        Err(error) if error.code() == UNSETTLED => {}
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
            if held != numbered.wanted {
                return Err(JobError::coded(
                    REVISION_MISMATCH,
                    format_args!("node {node} does not hold the firewall revision the Hub sent it"),
                ));
            }
            if report.access == Some(numbered.access) && numbered.access == access {
                return Ok(None);
            }
            (held, report.access.filter(|held| *held == numbered.access))
        }
    };
    let (Some(former), Some(former_access)) = (former, former_access) else {
        return Err(unknown(node));
    };
    let (snapshot, recorded) = queue.candidate(&numbered, access).await?;
    let reserved = db::transaction(async |_| {
        let now = db::get_node(node).await?;
        if now.is_none_or(|now| now.firewall != numbered) || fdb::change_running(node).await? {
            return Ok(None);
        }
        let input = json!({"access": access});
        let operation = operations::record(node, kinds::firewall::ACCESS, input).await?;
        let switch = Switch {
            operation: operation.id,
            order: format!("firewall-switch-{}", operation.id),
            access,
            candidate: Given {
                applied: snapshot.applied(),
                exposures: snapshot.strict_digest(),
                peer_addresses: queue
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
        fdb::reserve_switch(node, &switch, replaces).await?;
        Ok(Some((operation, switch)))
    });
    let Some((operation, switch)) = reserved.await.map_err(db_err)? else {
        return Err(busy(node));
    };
    let Queue { _claim: claim, .. } = queue;
    let node = node.to_owned();
    operations::run(state, operation.clone(), move |state| async move {
        let queue = Queue {
            state: &state,
            node: &node,
            records: None,
            _claim: claim,
        };
        let ended = queue.carry_out(switch, snapshot).await;
        answer(&node, access, ended).await
    });
    Ok(Some(operation))
}

/// The job of a switch that a restart of the Hub cut off. It never sends the order again: what the node says became of it, now or
/// with its next report, settles it.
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
    Err(error.with_details(json!({"access": confirmed, "requested": access})))
}

fn busy(node: &str) -> JobError {
    JobError::coded(
        "operation.target_busy",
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
