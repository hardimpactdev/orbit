//! `firewall.allow`, `firewall.deny` and `firewall.remove`: one rule change, carried out by the node's next complete
//! firewall snapshot ([`crate::firewall::snapshot`]), then the node's table read back with `firewall.list` so each rule's
//! drift is recorded. [`audit`] reads `firewall.audit` and stores nothing.
//!
//! The outcome is the rule's own: `changed: false` on an allow or deny is `rule_exists` (the node already held the rule),
//! a remove of a rule the node did not hold is `rule_absent` (a success). A refusal or failure marks the rule `failed`
//! with its `firewall_rule.*` code ([`crate::firewall::error`]).
//!
//! `firewall.access` gives the node another access through the same queue ([`crate::firewall::snapshot::switch`]).

use crate::operations::JobError;

use chrono::Utc;
use orbit_proto::{
    firewall::{Report, audit::Audit, exposure::Access},
    rpc::{Call, FirewallAudit, FirewallList},
};
use serde_json::json;

use super::{JobResult, call, db_err, node_liveness};
use crate::{
    AppState,
    db::{
        Operation,
        firewall::{self as fdb, Change, Ended, Outcome, drift},
    },
    firewall::{
        self,
        snapshot::{self, switch},
    },
    operations::interrupt,
    presence::Liveness,
};

pub use orbit_hub_core::operations::kinds::firewall::ACCESS;
pub use orbit_hub_core::operations::kinds::firewall::ALLOW;
pub use orbit_hub_core::operations::kinds::firewall::DENY;
pub use orbit_hub_core::operations::kinds::firewall::REMOVE;

/// The kind of a rule's create: `firewall.allow` or `firewall.deny`.
pub fn create_kind(rule_action: &str) -> &'static str {
    if rule_action == "deny" { DENY } else { ALLOW }
}

/// The job of the firewall Operation `op`.
pub async fn job(state: AppState, op: Operation) -> JobResult {
    let result = async {
        let change = change_of(&op)?;
        if fdb::get(&op.node, change.rule)
            .await
            .map_err(db_err)?
            .is_none()
        {
            return Err(JobError::coded(
                "firewall_rule.not_found",
                format_args!("node {} has no rule {}", op.node, change.rule),
            ));
        }
        let ended = snapshot::change(&state, &op.node, &change).await?;
        answer(&state, &op, &change, ended).await
    }
    .await;
    crate::extensions::firewall_changed(op.node);
    result
}

/// The job of a firewall Operation a Hub restart cut off. It sends the change no second time: when it was sent, what the
/// node applied says how it ended, and the job waits until the node can say so.
pub async fn resume(state: AppState, op: Operation) -> JobResult {
    let result = async {
        let change = change_of(&op)?;
        match snapshot::recover(&state, &op.node, &change).await {
            Ok(ended) => answer(&state, &op, &change, ended).await,
            Err(error) => {
                fdb::fail(change.rule, error.code()).await.map_err(db_err)?;
                Err(error)
            }
        }
    }
    .await;
    crate::extensions::firewall_changed(op.node);
    result
}

/// The job of `firewall.access`: succeeds only once the node said that it has the access.
pub async fn switch(state: AppState, op: Operation) -> JobResult {
    let access = access_of(&op)?;
    let done = switch::switch(&state, &op.node, op.id, access).await?;
    Ok(switched(&op, access, &done))
}

/// The job of a `firewall.access` that a Hub restart cut off. It sends nothing a second time: the node's own report says how it ended.
pub async fn resume_switch(state: AppState, op: Operation) -> JobResult {
    let access = access_of(&op)?;
    let done = switch::recover(&state, &op.node, op.id).await?;
    Ok(switched(&op, access, &done))
}

/// The access that the Operation asks for.
///
/// # Errors
///
/// When its input names none.
pub fn access_of(op: &Operation) -> Result<Access, JobError> {
    serde_json::from_value(op.input["access"].clone())
        .map_err(|_| "the firewall Operation names no access".into())
}

fn switched(op: &Operation, access: Access, done: &switch::Done) -> serde_json::Value {
    json!({
        "node": op.node,
        "access": access,
        "changed": done.changed,
        "revision": done.revision,
    })
}

fn change_of(op: &Operation) -> Result<Change, JobError> {
    Ok(Change {
        operation: op.id,
        rule: op.input["rule_id"]
            .as_i64()
            .ok_or("the firewall Operation names no rule")?,
        removes: op.kind == REMOVE,
        held: false,
    })
}

/// The Operation's result for a change that `ended`, the same whether the node's answer, its report or the record of an
/// earlier run told so.
async fn answer(state: &AppState, op: &Operation, change: &Change, ended: Ended) -> JobResult {
    let Outcome {
        held,
        table,
        rules,
        revision,
    } = match ended {
        Ended::Applied(outcome) => outcome,
        Ended::Protected => {
            refresh(state, &op.node).await;
            return Ok(json!({"rule_id": null, "outcome": "rule_exists", "protected": true}));
        }
        Ended::Refused(code) => {
            fdb::fail(change.rule, &code).await.map_err(db_err)?;
            return Err(if code == interrupt::CODE {
                JobError::from(interrupt::error(op)).with_code(code)
            } else {
                JobError::coded(code, "the node does not hold the change")
            });
        }
    };
    let drifts = refresh(state, &op.node).await;
    let outcome = match (change.removes, held) {
        (true, true) => "removed",
        (true, false) => "rule_absent",
        (false, true) => "rule_exists",
        (false, false) => "applied",
    };
    let mut out = json!({
        "rule_id": change.rule,
        "outcome": outcome,
        "table": table,
        "rules": rules,
        "revision": revision,
    });
    if !change.removes {
        let drift = drifts.get(&change.rule).copied();
        out["drift"] = json!(drift.unwrap_or(drift::UNVERIFIABLE));
    }
    Ok(out)
}

/// What a read of the node's table found.
pub enum Read {
    /// The table as `firewall.list` answered it.
    Listed(Report),
    /// The node could not be read: the code of why.
    Unverifiable(String),
}

/// Reads the node's table with `firewall.list` and records each rule's drift. Answers the drift by rule id; a node that
/// cannot be read keeps the drift it had.
pub async fn refresh(state: &AppState, node: &str) -> std::collections::HashMap<i64, &'static str> {
    match read_and_record(state, node).await {
        Ok((drifts, _)) => drifts,
        Err(err) => {
            tracing::warn!(%err, node, "firewall drift not recorded");
            Default::default()
        }
    }
}

/// Asks `node` one firewall read. The inner error is the code of why the node could not be read.
async fn ask<C: Call>(
    state: &AppState,
    node: &str,
    question: &C,
) -> Result<Result<C::Reply, String>, String> {
    Ok(match node_liveness(state, node).await? {
        Some(Liveness::Online) => call(state, node, question)
            .await
            .map_err(|e| firewall::error(&e).0),
        None | Some(Liveness::Agentless | Liveness::Offline { .. } | Liveness::NotSeen) => {
            Err("node.offline".into())
        }
    })
}

/// Reads who reaches what on `node` with `firewall.audit`, or the code of why the node could not be read.
pub async fn audit(state: &AppState, node: &str) -> Result<Result<Audit, String>, String> {
    ask(state, node, &FirewallAudit {}).await
}

/// [`refresh`], answering also what was read.
pub async fn read_and_record(
    state: &AppState,
    node: &str,
) -> Result<(std::collections::HashMap<i64, &'static str>, Read), String> {
    let read = match ask(state, node, &FirewallList {}).await? {
        Ok(report) => Read::Listed(report),
        Err(code) => Read::Unverifiable(code),
    };
    let mut drifts = std::collections::HashMap::new();
    if let Read::Listed(listed) = &read {
        let now = Utc::now();
        for rule in fdb::list(Some(node)).await.map_err(db_err)? {
            let d = firewall::drift(&rule, listed);
            fdb::set_drift(rule.id, d, now).await.map_err(db_err)?;
            drifts.insert(rule.id, d);
        }
    }
    Ok((drifts, read))
}
