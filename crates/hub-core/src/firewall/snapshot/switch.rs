//! One node's change between legacy and strict access (`node:firewall-access:set`), carried out by its own Operation.
//!
//! - The snapshot with the other access is a candidate ([`fdb::Switch`]). It is saved with its revision before it is sent, apart
//!   from the number the node has, so every other sender goes on with the access that the node confirmed last.
//! - Only the node says how it ended, once no change is under way there: the candidate is confirmed when the node names its revision,
//!   digest and access. A receipt, a cached report or silence settles nothing, and nothing is sent twice.
//! - When the node holds an older snapshot, the Hub first stops confirming the candidate, then asks again. From then on the
//!   node can keep it no more, so what it says is final. Its next snapshot gets a higher revision than the candidate.
//! - Strict access is refused as long as something could be cut off or could not be settled ([`refuse`]), at the request and again
//!   from the records that the candidate is built from. Legacy access only needs a node that answers.

use orbit_proto::firewall::{BootUnitState, FirewallState, PolicyMode};

use super::*;
use crate::db::firewall::{Ahead, Switch, Switched};

/// The node's agent cannot carry out a switch, or cannot say how it ended.
pub const AGENT_OUTDATED: &str = "firewall.agent_outdated";
/// `ufw` decides on the node, so its access has no effect.
pub const UFW_ACTIVE: &str = "firewall.ufw_active";
/// The node does not hold what the Hub wants, or not as it should.
pub const NOT_IN_SYNC: &str = "firewall.not_in_sync";
/// The node has rules that failed or are not finished.
pub const RULES_UNFINISHED: &str = "firewall.rules_unfinished";
/// Nobody knows which websocket listener of the node a side of an Instance uses.
pub const LISTENER_UNRESOLVED: &str = "firewall.listener_unresolved";

/// Every code with which [`refuse`] names what to resolve.
pub const REFUSALS: [&str; 12] = [
    "node.offline",
    AGENT_OUTDATED,
    UFW_ACTIVE,
    "firewall.boot_unit_missing",
    "firewall.boot_unit_disabled",
    "firewall.boot_unit_failed",
    "firewall.boot_unit_unknown",
    REVISION_CONFLICT,
    CHANGE_UNFINISHED,
    NOT_IN_SYNC,
    RULES_UNFINISHED,
    LISTENER_UNRESOLVED,
];

/// How often a job whose answer was lost asks the node again while it is connected. The node's reports and a new connection wake
/// it before that.
const AGAIN: Duration = if cfg!(any(test, feature = "test-fixtures")) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(15)
};

/// What a switch did for the job that asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    /// Whether the node had another access before.
    pub changed: bool,
    pub revision: u64,
}

/// Gives `node` the `access` for the running `operation`, and answers once the node itself said that it holds it.
///
/// # Errors
///
/// Why it was refused, with nothing changed; or why the node keeps the access it had.
pub async fn switch(
    state: &AppState,
    node: &str,
    operation: Uuid,
    access: Access,
) -> Result<Done, JobError> {
    // Nothing is sent before the candidate is saved, so any failure up to there leaves everything as it is.
    let queue = Queue::enter(state, node).await?;
    let (snapshot, switch) = match queue.reserve(operation, access).await? {
        Reserved::Held(revision) => {
            return Ok(Done {
                changed: false,
                revision,
            });
        }
        Reserved::Candidate(candidate) => *candidate,
    };
    let apply = Apply {
        snapshot,
        adds: None,
    };
    let sent = queue.send(apply).await;
    // The node may hold it now, so a cancel no longer keeps its outcome from being recorded.
    let concluded = Box::pin(cancel::settling(queue.conclude_switch(&switch, sent))).await;
    drop(queue);
    match concluded {
        Ok(ended) => done(node, ended),
        Err(lost) => match settled(state, node, operation).await? {
            // The node knows of no reason: it never got the order, or it ended before it was loaded.
            Switched::Kept { access, code, .. } if code == operations::interrupt::CODE => {
                Err(kept(node, access, lost.code(), lost.message()))
            }
            ended => done(node, ended),
        },
    }
}

/// How the switch of an `operation` ended that a Hub restart cut off. One that was sent, or could have been, is settled from what the
/// node says it holds, however long the node is away. It is never sent again.
///
/// # Errors
///
/// Why the node keeps the access it had, or that nothing was sent.
pub async fn recover(state: &AppState, node: &str, operation: Uuid) -> Result<Done, JobError> {
    let saved = db::get_node(node).await.map_err(db_err)?;
    let saved = saved.and_then(|record| record.firewall.switch);
    let open = saved.is_some_and(|saved| saved.operation == operation);
    let ended = fdb::switched(operation).await.map_err(db_err)?;
    if ended.is_none() && !open {
        return Err(JobError::coded(
            operations::interrupt::CODE,
            format_args!("the Hub restarted before it sent node {node} anything; start it again"),
        ));
    }
    done(node, settled(state, node, operation).await?)
}

/// Why `node` cannot be given `access` now, by its last report and the records. Nothing is changed or sent.
///
/// # Errors
///
/// One of the [`REFUSALS`], or that the records do not read.
pub async fn refuse(state: &AppState, node: &db::Node, access: Access) -> Result<(), JobError> {
    let name = &node.name;
    if !state.presence.is_online(name) {
        return Err(JobError::coded(
            "node.offline",
            format_args!("node {name} is offline"),
        ));
    }
    carries_out(state, name, access)?;
    if access == Access::Legacy {
        return Ok(());
    }
    let reported = state.node_states.latest(name);
    let mut reported = reported.and_then(|report| report.firewall);
    if let (Some(took), Some(reported)) = (state.firewall_attempts.took(name), &mut reported) {
        reported.applied = Some(took);
    }
    let rules = fdb::list(Some(name)).await.map_err(db_err)?;
    let records = Records::load(state, None).await?;
    let record = records.node(name).unwrap_or(node);
    is_ready(state, record, reported.as_ref(), &rules)?;
    is_resolved(&records, name)
}

/// Refuses an agent that cannot carry out the switch or say how it ended.
fn carries_out(state: &AppState, node: &str, access: Access) -> Result<(), JobError> {
    let known = state.node_states.known_roles(node);
    let needed: &[&str] = match access {
        Access::Strict => &[
            FIREWALL_SNAPSHOT_CAPABILITY,
            FIREWALL_STRICT_CAPABILITY,
            FIREWALL_GRANTS_CAPABILITY,
            FIREWALL_ACCESS_CAPABILITY,
        ],
        Access::Legacy => &[FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_ACCESS_CAPABILITY],
    };
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|capability| !known.supports(capability))
        .collect();
    let latest = state.node_states.latest(node);
    let says = latest.is_some_and(|latest| latest.firewall.is_some_and(|f| f.access.is_some()));
    let why = if !missing.is_empty() {
        format!("lacks {}", missing.join(", "))
    } else if access == Access::Strict && !says {
        "did not say yet which access the node has".to_owned()
    } else {
        return Ok(());
    };
    Err(JobError::coded(
        AGENT_OUTDATED,
        format_args!("the agent of node {node} {why}; update it first"),
    ))
}

/// Refuses a node that is not ready for strict access: `reported` is what it last said, `node` its record and `rules` its rules.
fn is_ready(
    state: &AppState,
    node: &db::Node,
    reported: Option<&FirewallState>,
    rules: &[fdb::Rule],
) -> Result<(), JobError> {
    let name = &node.name;
    let refused = |code: &str, why: &dyn std::fmt::Display| {
        Err(JobError::coded(code, format_args!("node {name} {why}")))
    };
    let Some(reported) = reported else {
        return refused(NOT_IN_SYNC, &"has yet to report its firewall");
    };
    if [Some(reported.mode), reported.detected_mode].contains(&Some(PolicyMode::Coexist)) {
        let why = "is a shared host whose own ufw decides who gets in, so its access has no effect";
        return refused(UFW_ACTIVE, &why);
    }
    let boot = reported.boot.as_ref();
    let unit = match boot.map_or(BootUnitState::Missing, |unit| unit.state) {
        BootUnitState::Enabled if boot.is_some_and(|unit| unit.failure.is_some()) => {
            Some(("firewall.boot_unit_failed", "failed at the last boot"))
        }
        BootUnitState::Enabled => None,
        BootUnitState::Disabled => Some(("firewall.boot_unit_disabled", "is off")),
        BootUnitState::Missing => Some(("firewall.boot_unit_missing", "is not installed")),
        BootUnitState::Unknown => Some(("firewall.boot_unit_unknown", "could not be checked")),
    };
    if let Some((code, why)) = unit {
        let why = format!("would boot without its firewall: orbit-agent-firewall.service {why}");
        return refused(code, &why);
    }
    let numbered = &node.firewall;
    if numbered.change.is_some() || numbered.switch.is_some() {
        return Err(unfinished(name, "its answer was lost"));
    }
    if numbered.conflict {
        return Err(conflict(name));
    }
    let drift = crate::converge::firewall_drift(node, reported, state.firewall_ports.transport());
    if !drift.is_empty() {
        let why = format!(
            "is not in sync ({}); converge it and wait until it is",
            drift.join(", ")
        );
        return refused(NOT_IN_SYNC, &why);
    }
    let open: Vec<String> = rules
        .iter()
        .filter(|rule| rule.status != fdb::status::ACTIVE || rule.held != Some(true))
        .map(|rule| format!("{} ({})", rule.id, rule.status))
        .collect();
    if !open.is_empty() {
        let why = format!(
            "has firewall rules that failed or are not finished: {}; create or remove them again",
            open.join(", ")
        );
        return refused(RULES_UNFINISHED, &why);
    }
    Ok(())
}

/// Refuses a node that may hold the websocket listener of a side nobody can tell. Its Instance could lose it, and the Hub never
/// guesses which one it is.
fn is_resolved(records: &Records, node: &str) -> Result<(), JobError> {
    let derived = records.derive_strict(node).unwrap_or_default();
    if derived.unresolved.is_empty() {
        return Ok(());
    }
    let sides: Vec<String> = derived
        .unresolved
        .iter()
        .map(|side| format!("Instance {} ({})", side.instance_id, side.side))
        .collect();
    let error = JobError::coded(
        LISTENER_UNRESOLVED,
        format_args!(
            "no record tells which websocket listener these sides use, and it can be the one on node {node}: {}. Deploy each Instance, or change its attachments, first",
            sides.join(", ")
        ),
    );
    let listed = derived.unresolved.iter().map(
        |side| json!({"instance_id": side.instance_id, "side": side.side, "node": side.consumer}),
    );
    Err(error.with_details(json!({"unresolved_listeners": listed.collect::<Vec<_>>()})))
}

/// Waits until a sender settled the switch of `operation` from what the node said, and asks the node itself now and then.
async fn settled(state: &AppState, node: &str, operation: Uuid) -> Result<Switched, JobError> {
    let mut settled = state.firewall_attempts.settled.subscribe();
    let mut presence = state.presence.changes();
    cancel::wait(async {
        loop {
            settled.borrow_and_update();
            presence.borrow_and_update();
            if let Some(ended) = fdb::switched(operation).await.map_err(db_err)? {
                return Ok(ended);
            }
            if db::get_node(node).await.map_err(db_err)?.is_none() {
                return Err(JobError::coded(
                    "node.not_found",
                    format_args!("node {node} was removed"),
                ));
            }
            if state.presence.is_online(node) {
                // Of its own: a cancel of this wait must not cut off what it settles or sends.
                let (hub, name) = (state.clone(), node.to_owned());
                let asked = laravel::task::spawn(async move { deliver(&hub, &name).await });
                match asked.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%node, code = error.code(), %error, "a switch of the firewall access waits for the node");
                    }
                    Err(error) => {
                        tracing::warn!(%node, %error, "could not ask the node about a switch of its firewall access");
                    }
                }
                if let Some(ended) = fdb::switched(operation).await.map_err(db_err)? {
                    return Ok(ended);
                }
            }
            tokio::select! {
                _ = settled.changed() => {}
                _ = presence.changed() => {}
                () = tokio::time::sleep(AGAIN) => {}
            }
        }
    })
    .await
}

fn done(node: &str, ended: Switched) -> Result<Done, JobError> {
    match ended {
        Switched::Confirmed { revision } => Ok(Done {
            changed: true,
            revision,
        }),
        Switched::Kept {
            access,
            code,
            reason,
        } => Err(kept(node, access, &code, &reason)),
    }
}

/// Why the node still has the `access` it had. The `reason` can start with the `code` already.
fn kept(node: &str, access: Access, code: &str, reason: &str) -> JobError {
    let reason = reason
        .strip_prefix(code)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(reason);
    JobError::coded(
        code,
        format_args!("node {node} keeps {} access: {reason}", access.as_str()),
    )
}

/// What a switch found once it had its turn.
enum Reserved {
    /// The node has the access already, with this revision.
    Held(u64),
    /// The candidate, saved for the Operation.
    Candidate(Box<(Snapshot, Switch)>),
}

impl Queue<'_> {
    /// Checks everything again with what the node says now, builds the candidate and saves it. When it fails, nothing was saved.
    async fn reserve(&self, operation: Uuid, access: Access) -> Result<Reserved, JobError> {
        let (state, node) = (self.state, self.node);
        loop {
            require_online(state, node)
                .await
                .map_err(|e| JobError::coded("node.offline", e))?;
            carries_out(state, node, access)?;
            // The way back replaces a firewall this Hub never sent, as an operator's converge does: the node may only be reached so.
            let Some(inspected) = self.inspect(access == Access::Legacy).await? else {
                return Err(conflict(node));
            };
            let revision = inspected.next();
            let Inspected {
                numbered,
                rules,
                report,
                conflict: foreign,
            } = inspected;
            // Nothing stands in for the node's own word here ([`Queue::knows_access`]).
            let Some(has) = report.access else {
                return Err(JobError::coded(
                    ACCESS_UNKNOWN,
                    format_args!("node {node} does not say which firewall access it has"),
                ));
            };
            if has == access && numbered.access == access && !foreign {
                return Ok(Reserved::Held(
                    report.applied.map_or(0, |held| held.revision),
                ));
            }
            let records = Records::load(state, None).await?;
            if access == Access::Strict {
                let record = records.node(node).ok_or("the node was removed")?;
                let latest = state.node_states.latest(node);
                // The node just said this itself, after every change that its last report can still tell of.
                let now = latest.and_then(|latest| latest.firewall).map(|latest| {
                    let waited = latest.unconfirmed == Some(Unconfirmed::Waiting);
                    FirewallState {
                        applied: report.applied,
                        access: report.access,
                        in_sync: Some(report.in_sync),
                        unconfirmed: latest.unconfirmed.filter(|_| !waited),
                        ..latest
                    }
                });
                is_ready(state, record, now.as_ref(), &rules)?;
                is_resolved(&records, node)?;
            }
            let records = records.with_access(node, access);
            let read = Some(&records);
            let (mut snapshot, recorded) = content(state, node, &rules, None, None, read).await?;
            snapshot.revision = revision;
            let switch = Switch {
                operation,
                access,
                candidate: self.given(&snapshot, recorded),
                retired: false,
            };
            if fdb::reserve(node, &numbered, &switch)
                .await
                .map_err(db_err)?
            {
                return Ok(Reserved::Candidate(Box::new((snapshot, switch))));
            }
            // The Cluster LAN changed meanwhile, or the Operation ended.
            let running = db::get_operation(operation).await.map_err(db_err)?;
            if running.is_none_or(|op| op.status != db::Status::Running) {
                return Err(rpc::cancelled());
            }
        }
    }

    /// Settles the `switch` whose order was `sent` with what the node says now. The answer to the order alone settles nothing: it
    /// only gives the reason when the node knows none. The error is that reason, or why the node could not say it: the switch then
    /// stays saved for its next report.
    async fn conclude_switch(
        &self,
        switch: &Switch,
        sent: Result<OrderReceiptOutcome, JobError>,
    ) -> Result<Switched, JobError> {
        let refused = match sent {
            Ok(OrderReceiptOutcome::Receipt(receipt)) => receipt.into_result().err(),
            Ok(OrderReceiptOutcome::FencedPreStart) => Some(rpc::cancelled()),
            Err(error) => Some(error),
        };
        let settled = async {
            let report = self.stable().await?;
            self.settle_switch(switch, report, refused.as_ref()).await
        };
        match settled.await {
            Ok((ended, _)) => {
                if matches!(ended, Switched::Kept { .. }) {
                    self.take_back().await;
                }
                Ok(ended)
            }
            Err(unread) => {
                tracing::warn!(node = self.node, error = %unread, "a switch of the firewall access waits for the node's report");
                Err(refused.unwrap_or(unread))
            }
        }
    }

    /// Ends the saved `switch` with what the node said in `report`, for the reason `refused` when it keeps its access and names none
    /// itself. Answers how it ended, and what the node said last.
    ///
    /// # Errors
    ///
    /// When that is not certain: the switch stays as it is.
    pub(super) async fn settle_switch(
        &self,
        switch: &Switch,
        mut report: Report,
        refused: Option<&JobError>,
    ) -> Result<(Switched, Report), JobError> {
        let Ahead { applied: sent, .. } = switch.candidate;
        let before = self.record().await?.firewall.access;
        let mut retired = switch.retired;
        loop {
            let Some(access) = report.access else {
                return Err(unfinished(self.node, "it does not say which access it has"));
            };
            let reverted = report.reverted.as_ref().filter(|r| r.applied == sent);
            let foreign = report
                .applied
                .is_some_and(|held| held != sent && held.conflicts_with(Some(sent)));
            let because = |code: &str, reason: &str| Switched::Kept {
                access,
                code: code.to_owned(),
                reason: reason.to_owned(),
            };
            let ended = if report.applied == Some(sent) {
                if access != switch.access {
                    return Err(unfinished(
                        self.node,
                        "it names the snapshot, and another access than that gives",
                    ));
                }
                Switched::Confirmed {
                    revision: sent.revision,
                }
            } else if foreign {
                let error = conflict(self.node);
                because(error.code(), error.message())
            } else if access == switch.access && access != before {
                return Err(unfinished(
                    self.node,
                    "it names the access, and another snapshot than gives it",
                ));
            } else if !retired {
                // An order of it can still be on its way, or the node can have the Hub's answer already. Without another answer
                // the node keeps it no more, so what it says next is final.
                fdb::retire(self.node, switch).await.map_err(db_err)?;
                retired = true;
                report = self.stable().await?;
                continue;
            } else if let Some(reverted) = reverted {
                let code = reverted.error.split(':').next().unwrap_or_default();
                because(code, &reverted.error)
            } else if let Some(error) = refused {
                because(error.code(), error.message())
            } else {
                because(
                    operations::interrupt::CODE,
                    "its answer was lost, and the node does not hold the snapshot",
                )
            };
            fdb::end_switch(self.node, switch, &ended)
                .await
                .map_err(db_err)?;
            if foreign {
                fdb::set_conflict(self.node).await.map_err(db_err)?;
            }
            if let Switched::Confirmed { .. } = ended {
                self.state.firewall_attempts.take(self.node, Some(sent));
            }
            self.wake();
            return Ok((ended, report));
        }
    }
}
