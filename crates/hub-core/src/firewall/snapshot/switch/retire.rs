//! Retires `ufw` on a shared host: Orbit's own table decides there afterwards, with the access the node has.
//!
//! - It is a [`Switch`] that [`fdb::Retires`] `ufw`. While it is open nothing else is sent to the node, and nobody creates or destroys
//!   a rule of it ([`fdb::change_running`]).
//! - Somebody has to accept that the rules in `ufw` that are not Orbit's stop applying, by the digest the node gives for them
//!   ([`preflight`]). That digest is asked for again at the retirement's turn, and the node compares it a last time itself.
//! - The candidate holds the allows that waited for this. They stay waiting until the node said that it kept the candidate. Then they,
//!   the revision and what the extensions keep for the node change in one write.
//! - Neither the time that passed nor the mode from before says how it ended. Only what the node, at rest, says of this very order does,
//!   together with the mode and the snapshot that fit it ([`standing`]). The order is never sent again.
//! - An order that the node refused before it wrote anything down is known by its receipt. When the answer is lost, the node's journal
//!   still has that ([`Queue::refused_retirement`]).
//! - Once the order can have gone out, a cancel no longer ends the Operation: only the node can.

use orbit_proto::FIREWALL_UFW_RETIRE_CAPABILITY;
use orbit_proto::firewall::Retire;
use orbit_proto::firewall::switch::Retirement;
use orbit_proto::firewall::ufw::Preflight;
use orbit_proto::rpc::FirewallUfwPreflight;

use super::*;
use crate::db::firewall::Retires;

/// The node's agent cannot retire `ufw`.
pub const UNSUPPORTED: &str = "firewall.ufw_retire_unsupported";
/// `ufw` does not decide on this node.
pub const COEXIST_REQUIRED: &str = "firewall.coexist_required";
/// The node has strict access, which a retirement would have to keep.
pub const LEGACY_REQUIRED: &str = "firewall.legacy_required";
/// `ufw` has rules that Orbit did not create, and nobody accepted that they stop applying.
pub const RULES_UNOWNED: &str = "firewall.ufw_rules_unowned";
/// The rules in `ufw` are not those that somebody accepted.
pub const RULES_CHANGED: &str = "firewall.ufw_rules_changed";
/// Nobody can tell which rules `ufw` has.
const UNREADABLE: &str = "firewall.ufw_unreadable";
/// Why the node itself does not answer with its rules.
const PREFLIGHT_CODES: [&str; 4] = [
    "firewall.ufw_inactive",
    UNREADABLE,
    "firewall.ufw_manages_builtins",
    "firewall.ufw_rules_too_large",
];

/// How long the node's journal may take to answer with a receipt that it has.
const RECALL: Duration = Duration::from_secs(30);

pub(super) fn not_shared(node: &str) -> Refusal {
    let why = format_args!("ufw does not decide on node {node}, so there is nothing to retire");
    Refusal::new(COEXIST_REQUIRED, why)
}

/// Judges by the records and the node's last report whether `ufw` can be retired there. It changes nothing.
///
/// The table that decides afterwards is the one that the Hub knows. So the node's whole firewall has to be settled, and every rule of
/// it but the waiting ones finished: one that failed would be missing without a word.
async fn ready(state: &AppState, node: &db::Node, when: When) -> Result<(), NotReady> {
    let name = &node.name;
    is_online(state, name).await?;
    let known = state.node_states.known_roles(name);
    let needs = [
        FIREWALL_STRICT_CAPABILITY,
        FIREWALL_ACCESS_CAPABILITY,
        FIREWALL_UFW_RETIRE_CAPABILITY,
    ];
    if !takes(state, node) || !needs.iter().all(|need| known.supports(need)) {
        let why = format_args!("the agent of node {name} cannot retire ufw; update it first");
        return Err(Refusal::new(UNSUPPORTED, why).into());
    }
    settled_firewall(state, node, when, PolicyMode::Coexist)?;
    if node.firewall.access != Access::Legacy {
        return Err(strict(name).into());
    }
    finished_rules(name, |rule| rule.waiting).await
}

fn strict(node: &str) -> Refusal {
    let why = format_args!("node {node} has strict access; switch it to legacy access first");
    Refusal::new(LEGACY_REQUIRED, why)
}

/// Asks the node for the rules in `ufw` that are not Orbit's.
async fn preflight(state: &AppState, node: &str) -> Result<Preflight, Refusal> {
    let read = call(state, node, &FirewallUfwPreflight {}).await;
    let mut held = read.map_err(|error| {
        let code = error.split(": ").next().unwrap_or_default();
        let known = PREFLIGHT_CODES.into_iter().find(|known| *known == code);
        let why = orbit_redact::redact_credentials(&error);
        Refusal::new(
            known.unwrap_or(UNREADABLE),
            format_args!("node {node} does not say which rules ufw has: {why}"),
        )
    })?;
    // No list may pass for an empty one.
    if held.rules.is_empty() != (held.ufw_rules_sha256 == Digest::of(b"")) {
        let why = format_args!("the rules in ufw that node {node} lists are not those it counted");
        return Err(Refusal::new(UNREADABLE, why));
    }
    // Another build of the agent may have left something in a comment.
    for rule in &mut held.rules {
        *rule = orbit_redact::redact_credentials(rule);
    }
    Ok(held)
}

fn refuse_rules(code: &'static str, why: impl std::fmt::Display, held: &Preflight) -> Refusal {
    Refusal {
        details: Some(json!({
            "rules": held.rules, "ufw_rules_sha256": held.ufw_rules_sha256,
        })),
        ..Refusal::new(code, why)
    }
}

/// Refuses the rules that the node `held` unless they are the `accepted` ones, or there are none and nobody named any.
fn accepts(node: &str, held: &Preflight, accepted: Option<Digest>) -> Result<(), Refusal> {
    if accepted.map_or(held.rules.is_empty(), |digest| {
        digest == held.ufw_rules_sha256
    }) {
        return Ok(());
    }
    if held.rules.is_empty() {
        return Err(changed(node, held));
    }
    let why = format_args!(
        "ufw on node {node} has rules that Orbit did not create ({}), and they stop applying; send ufw_rules_sha256 back to accept that",
        held.rules.len()
    );
    Err(refuse_rules(RULES_UNOWNED, why, held))
}

fn changed(node: &str, held: &Preflight) -> Refusal {
    let why = format_args!("the rules in ufw on node {node} are not the accepted ones any more");
    refuse_rules(RULES_CHANGED, why, held)
}

/// The allows of `node` that wait for this.
async fn waiting(node: &str) -> db::Result<BTreeSet<i64>> {
    let rules = fdb::list(Some(node)).await?;
    let rules = rules.into_iter().filter(|rule| rule.waiting);
    Ok(rules.map(|rule| rule.id).collect())
}

/// Asks the extensions whether what they keep for the node can follow it.
async fn followed(node: &str, allows: &BTreeSet<i64>) -> Result<(), Refusal> {
    let allows: Vec<i64> = allows.iter().copied().collect();
    let ready = crate::extensions::ufw_retirement_ready(node, &allows).await;
    ready.map_err(|refusal| Refusal {
        code: refusal.code,
        why: refusal.message,
        details: refusal.details,
    })
}

/// Records the Operation that is to retire `ufw` on `node`, whose rules that are not Orbit's somebody `accepted` to lose, and starts to
/// wait for its turn.
///
/// # Errors
///
/// [`NotReady::Refused`] when the node cannot do it ([`ready`]), an extension cannot follow it, nobody accepted the rules it has now
/// ([`RULES_UNOWNED`]), or another firewall Operation of it is open. Nothing is on record then.
pub async fn start(
    state: &AppState,
    node: &db::Node,
    accepted: Option<Digest>,
) -> Result<Operation, NotReady> {
    let name = &node.name;
    let is_busy = || NotReady::from(Refusal::new(TARGET_BUSY, busy_text(name)));
    let runs = fdb::change_running(name).await.map_err(db_err);
    if runs.map_err(JobError::from)? {
        return Err(is_busy());
    }
    ready(state, node, When::Asked).await?;
    let held = preflight(state, name).await?;
    // First, so that nobody accepts to lose rules for nothing.
    let allows = waiting(name).await.map_err(db_err);
    followed(name, &allows.map_err(JobError::from)?).await?;
    accepts(name, &held, accepted)?;
    let recorded = db::transaction(async |_| {
        if fdb::change_running(name).await? {
            return Ok(None);
        }
        let input = json!({"ufw_rules_sha256": held.ufw_rules_sha256});
        let queued = operations::record_waiting(name, kinds::firewall::UFW_RETIRE, input);
        queued.await.map(Some)
    });
    let Some(operation) = recorded.await.map_err(db_err).map_err(JobError::from)? else {
        return Err(is_busy());
    };
    let queued = operation.clone();
    operations::run_claiming(state, operation.clone(), move |state| run(state, queued));
    Ok(operation)
}

/// The job of a queued retirement.
async fn run(state: AppState, operation: Operation) -> JobResult {
    let node = operation.node.as_str();
    let accepted = Digest::deserialize(&operation.input["ufw_rules_sha256"])
        .map_err(|_| "the retirement of ufw names no accepted rules")?;
    let (queue, switch, snapshot) = Box::pin(begin(&state, operation.id, node, accepted)).await?;
    answer(node, Box::pin(queue.retire(switch, snapshot)).await)
}

/// Waits for the turn of the queued `operation`, and records its candidate for `node`.
///
/// Before that the node gets everything else the Hub wants. So the retirement changes who decides and brings the waiting allows, and
/// nothing else. The start of the Operation, the switch and its number are one write.
///
/// # Errors
///
/// - What [`start`] refuses, or `node.not_found`: something changed meanwhile.
/// - [`RULES_CHANGED`]: `ufw` has other rules than the accepted ones.
/// - [`REVISION_CONFLICT`], [`REVISION_MISMATCH`], [`BUSY`], [`UNCONFIRMED`], [`TABLE_DRIFTED`], [`UNKNOWN`]: what the node says it
///   holds now is not what the Hub wants, or it is not at rest.
/// - A cancel while it waits.
async fn begin<'a>(
    state: &'a AppState,
    operation: Uuid,
    node: &'a str,
    accepted: Digest,
) -> Result<(Queue<'a>, Switch, Snapshot), JobError> {
    let queue = Queue::enter(state, node).await?;
    ready(state, &queue.record().await?, When::Begins).await?;
    if fdb::change_beside(node, Some(operation))
        .await
        .map_err(db_err)?
    {
        return Err(busy(node));
    }
    if queue.deliver(None).await?["skipped"] == REVISION_CONFLICT {
        return Err(conflict(node));
    }
    let report = queue.ask().await?;
    let numbered = queue.record().await?.firewall;
    let former = shared(node, &numbered, &report).await?;
    let held = preflight(state, node).await.map_err(NotReady::from)?;
    if held.ufw_rules_sha256 != accepted {
        return Err(NotReady::from(changed(node, &held)).into());
    }
    let allows = waiting(node).await.map_err(db_err)?;
    followed(node, &allows).await.map_err(NotReady::from)?;
    let candidate = queue.candidate(&numbered, Access::Legacy, &allows).await?;
    let snapshot = candidate.snapshot;
    let reserved = db::transaction(async |_| {
        let now = db::get_node(node).await?;
        if now.is_none_or(|now| now.firewall != numbered)
            || fdb::change_beside(node, Some(operation)).await?
            || waiting(node).await? != allows
        {
            return Ok(Err(busy(node)));
        }
        if !db::claim_operation_in_tx(operation).await? {
            return Ok(Err(rpc::cancelled()));
        }
        let switch = Switch {
            operation,
            order: format!("ufw-retire-{operation}"),
            access: Access::Legacy,
            candidate: queue.given(&snapshot, candidate.recorded),
            former,
            former_access: Access::Legacy,
            sent: false,
            refused: None,
            retires: Some(Retires {
                allows,
                ufw_rules_sha256: accepted,
            }),
        };
        fdb::reserve_switch(node, &switch, None).await?;
        Ok(Ok(switch))
    });
    let switch = reserved.await.map_err(db_err)??;
    Ok((queue, switch, snapshot))
}

/// What `node`, a shared host at rest, holds by its `report`: the snapshot that the Hub `numbered` last, with legacy access.
///
/// # Errors
///
/// Why it is anything else.
async fn shared(
    node: &str,
    numbered: &fdb::Numbered,
    report: &Report,
) -> Result<Applied, JobError> {
    if !report.is_stable() {
        let why = format_args!("another change of the firewall of node {node} is under way");
        return Err(JobError::coded(BUSY, why));
    }
    if report
        .applied
        .is_some_and(|held| held.conflicts_with(numbered.wanted))
    {
        fdb::set_conflict(node).await.map_err(db_err)?;
        return Err(conflict(node));
    }
    let Some(held) = report.applied.filter(|_| report.applied == numbered.wanted) else {
        let why = format_args!("node {node} does not hold the firewall revision the Hub sent it");
        return Err(JobError::coded(REVISION_MISMATCH, why));
    };
    match (report.mode, report.access) {
        (Some(PolicyMode::Coexist), Some(Access::Legacy)) => {}
        (Some(PolicyMode::Coexist), Some(Access::Strict)) => {
            return Err(NotReady::from(strict(node)).into());
        }
        (Some(PolicyMode::Coexist), None) | (None, _) => return Err(unknown(node)),
        _ => return Err(NotReady::from(not_shared(node)).into()),
    }
    if report.unconfirmed.is_some() {
        let why = format_args!(
            "node {node} has a firewall change that the Hub did not confirm; converge the node"
        );
        return Err(JobError::coded(UNCONFIRMED, why));
    }
    if !report.in_sync {
        let why =
            format_args!("the table of node {node} is not the one it confirmed; converge the node");
        return Err(JobError::coded(TABLE_DRIFTED, why));
    }
    Ok(held)
}

/// The job of a retirement that a restart of the Hub cut off. A queued one has done nothing yet, so it waits for its turn again. One that
/// began never sends its order again: what the node says became of it, now or with a later report, settles it.
///
/// # Errors
///
/// Why `ufw` still decides on the node.
pub async fn resume(state: AppState, operation: Operation) -> JobResult {
    let node = operation.node.as_str();
    if operation.status == Status::Queued {
        known_again(&state, node).await?;
        return run(state, operation).await;
    }
    let ended = cancel::settling(async {
        if fdb::switched(operation.id).await.map_err(db_err)?.is_none()
            && let Err(error) = deliver(&state, node).await
        {
            tracing::warn!(%node, code = error.code(), %error, "could not settle an interrupted retirement of ufw yet");
        }
        settled(&state, node, operation.id).await
    });
    answer(node, ended.await)
}

/// The result of an Operation that ended so.
fn answer(node: &str, ended: Result<Switched, JobError>) -> JobResult {
    crate::extensions::firewall_changed(node.to_owned());
    match ended? {
        Switched::Confirmed(revision) => Ok(json!({
            "mode": PolicyMode::Enforce, "access": Access::Legacy, "revision": revision,
        })),
        Switched::Reverted(Failure { code, reason }) => {
            let error = JobError::from_parts(reason, Some(code), None);
            Err(error.with_details(json!({
                "mode": PolicyMode::Coexist, "access": Access::Legacy,
            })))
        }
    }
}

/// Reads `report` for the retirement `switch`. It ends only when the node, at rest, says so of this very order and snapshot, and has the
/// mode and the snapshot that fit. A shared host from before looks the same as one that went back, so that alone says nothing.
///
/// Nothing newer than the candidate goes out before the end is on record. So a node that holds something newer got it after the end that it
/// tells, from the Hub that a restore stopped. Whoever has the turn then finds that the node is ahead of the records.
pub(super) fn standing(switch: &Switch, report: &Report) -> Standing {
    let open = |why: &'static str| Standing::Open {
        why: why.into(),
        unheard: false,
    };
    let told = about(switch, report);
    // A node that cannot bring `ufw` back says why, and is not at rest.
    if let Some(failure) = told
        .filter(|told| matches!(told.phase, Phase::Pending | Phase::Unknown))
        .and_then(|told| told.failure.as_ref())
    {
        return Standing::Open {
            why: orbit_redact::redact_credentials(&failure.reason).into(),
            unheard: false,
        };
    }
    if !report.is_stable() {
        return open("another change of its firewall is under way");
    }
    let holds = |applied, mode| {
        report.applied == Some(applied)
            && report.mode == Some(mode)
            && report.access == Some(switch.access)
    };
    let is_former = holds(switch.former, PolicyMode::Coexist);
    let Some(told) = told else {
        return if switch.sent || !is_former {
            Standing::Open {
                why: "it says nothing about the order".into(),
                unheard: switch.sent && is_former,
            }
        } else {
            Standing::Reverted(never_ran(switch))
        };
    };
    if told.candidate != switch.candidate.applied {
        return open("it names another snapshot for the order");
    }
    let went_on = |mode| {
        let newer = |held: Applied| held.revision > switch.candidate.applied.revision;
        report.mode == Some(mode) && report.applied.is_some_and(newer)
    };
    match (told.phase, &told.failure) {
        (Phase::Confirmed, None)
            if holds(switch.candidate.applied, PolicyMode::Enforce)
                || went_on(PolicyMode::Enforce) =>
        {
            Standing::Confirmed
        }
        (Phase::Reverted, Some(failure)) if is_former || went_on(PolicyMode::Coexist) => {
            Standing::Reverted(failure.clone())
        }
        (Phase::Confirmed, Some(_)) => open("it says that it retired ufw, and why it did not"),
        (Phase::Reverted, None) => open("it does not say why it went back"),
        (Phase::Confirmed | Phase::Reverted, _) => {
            open("what it holds contradicts how it says the retirement of ufw ended")
        }
        (Phase::Pending | Phase::Unknown, _) => open("it has yet to end the retirement of ufw"),
    }
}

/// What `report` says of the order of `switch`.
fn about<'a>(switch: &Switch, report: &'a Report) -> Option<&'a Retirement> {
    let told = report.retirement.as_ref();
    told.filter(|told| told.order == switch.order)
}

/// Why the node refused the order of `receipt` before it wrote anything down about it; none when it may have. Otherwise it names the
/// retirement in a failure too.
fn refused(receipt: &ActionResult) -> Option<Failure> {
    (!receipt.ok && receipt.output["retirement"].is_null()).then(|| {
        let error = receipt.clone().into_result().expect_err("a failed receipt");
        failure(&error)
    })
}

impl Queue<'_> {
    /// Sends the order of the retirement `switch` and answers how it ended, however long that takes.
    async fn retire(self, switch: Switch, snapshot: Snapshot) -> Result<Switched, JobError> {
        let (state, node, operation) = (self.state, self.node, switch.operation);
        let retires = switch.retires.clone();
        let retires = retires.ok_or("the switch retires no ufw")?;
        // Before the order: from here on nobody but the node can say that it never ran.
        let mut switch = fdb::mark_switch(node, switch, None).await.map_err(db_err)?;
        state.firewall_attempts.mark(state, node, snapshot.revision);
        let order = json!(Retire {
            order: switch.order.clone(),
            snapshot,
            allows: retires.allows.iter().map(|id| id.unsigned_abs()).collect(),
            ufw_rules_sha256: retires.ufw_rules_sha256,
        });
        let sent = Box::pin(operations::send_order_receipt_outcome(
            state,
            node,
            action::FIREWALL_UFW_RETIRE,
            order,
            switch.order.clone(),
        ));
        let sent = sent.await;
        cancel::settling(async {
            let refused = match &sent {
                Ok(OrderReceiptOutcome::Receipt(receipt)) => refused(receipt),
                Ok(OrderReceiptOutcome::FencedPreStart) => Some(failure(&rpc::cancelled())),
                Err(_) => None,
            };
            // Whatever goes wrong here, the candidate stays on record and the node's next report is another try.
            let looked = async {
                if let Some(refused) = refused {
                    switch = self.refuse(switch, refused).await?;
                }
                self.look(&switch).await
            };
            if let Err(error) = looked.await {
                tracing::warn!(%node, code = error.code(), %error, "could not record how the retirement of ufw ended yet");
            }
            // Whoever has the turn next can settle it.
            drop(self);
            settled(state, node, operation).await
        })
        .await
    }

    /// Why the node refused the order of the retirement `switch` before it wrote anything down, by the receipt in its journal. None
    /// when it did not, or cannot be asked. It runs nothing.
    pub(super) fn refused_retirement<'s>(
        &'s self,
        switch: &'s Switch,
    ) -> BoxFuture<'s, Option<Failure>> {
        let kind = action::FIREWALL_UFW_RETIRE;
        let recalled =
            operations::recall_order_journal(self.state, self.node, kind, &switch.order, RECALL);
        Box::pin(async move {
            match recalled.await {
                Ok(receipt) => refused(&receipt),
                Err(error) => {
                    tracing::warn!(node = self.node, code = error.code(), %error, "could not recall what the node answered to the retirement of ufw");
                    None
                }
            }
        })
    }
}

#[cfg(test)]
#[path = "retire_tests.rs"]
mod tests;
