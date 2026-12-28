//! `firewall.allow`, `firewall.deny` and `firewall.remove`: one rule change, carried out by the node's next complete
//! firewall snapshot ([`crate::firewall::snapshot`]), then the node's table read back with `firewall.list` so each rule's
//! drift is recorded. [`audit`] reads `firewall.audit` and stores nothing.
//!
//! The outcome is the rule's own: `changed: false` on an allow or deny is `rule_exists` (the node already held the rule),
//! a remove of a rule the node did not hold is `rule_absent` (a success). A refusal or failure marks the rule `failed`
//! with its `firewall_rule.*` code ([`crate::firewall::error`]).

use crate::operations::JobError;

use chrono::Utc;
use orbit_proto::{
    firewall::{Report, audit::Audit},
    rpc::{Call, FirewallAudit, FirewallList},
};
use serde_json::json;

use super::{JobResult, call, db_err, node_liveness};
use crate::{
    AppState,
    db::{
        Operation,
        firewall::{self as fdb, Change, drift, status},
    },
    firewall::{
        self,
        snapshot::{self, Changed},
    },
    operations::interrupt,
    presence::Liveness,
};

pub use orbit_hub_core::operations::kinds::firewall::ALLOW;
pub use orbit_hub_core::operations::kinds::firewall::DENY;
pub use orbit_hub_core::operations::kinds::firewall::REMOVE;

/// The kind of a rule's create: `firewall.allow` or `firewall.deny`.
pub fn create_kind(rule_action: &str) -> &'static str {
    if rule_action == "deny" { DENY } else { ALLOW }
}

/// The job of the firewall Operation `op`.
pub async fn job(state: AppState, op: Operation) -> JobResult {
    let result = match change_of(&op) {
        Ok(change) => carry_out(&state, &op.node, change).await,
        Err(error) => Err(error),
    };
    crate::extensions::firewall_changed(op.node);
    result
}

/// The job of a firewall Operation a Hub restart cut off. It sends the change no second time: when it was sent, what the
/// node applied says how it ended.
pub async fn resume(state: AppState, op: Operation) -> JobResult {
    let result = settle(&state, &op).await;
    crate::extensions::firewall_changed(op.node);
    result
}

async fn settle(state: &AppState, op: &Operation) -> JobResult {
    let change = change_of(op)?;
    if let Err(error) = snapshot::deliver(state, &op.node).await {
        tracing::warn!(node = %op.node, code = error.code(), %error, "an interrupted firewall change waits for the node's report");
    }
    let rule = fdb::get(&op.node, change.rule).await.map_err(db_err)?;
    match rule {
        None if change.removes => Ok(json!({"rule_id": change.rule, "outcome": "removed"})),
        Some(rule) if change.removes && rule.held == Some(false) => {
            fdb::delete(rule.id).await.map_err(db_err)?;
            Ok(json!({"rule_id": rule.id, "outcome": "rule_absent"}))
        }
        Some(rule) if !change.removes && rule.held == Some(true) => {
            fdb::set_status(rule.id, status::ACTIVE, None, Utc::now())
                .await
                .map_err(db_err)?;
            let drift = refresh(state, &op.node).await;
            Ok(json!({
                "rule_id": rule.id,
                "outcome": "applied",
                "drift": drift.get(&rule.id).copied().unwrap_or(drift::UNVERIFIABLE),
            }))
        }
        _ => {
            interrupt::release(op).await.map_err(db_err)?;
            Err(JobError::from(interrupt::error(op)).with_code(interrupt::CODE))
        }
    }
}

fn change_of(op: &Operation) -> Result<Change, JobError> {
    Ok(Change {
        operation: op.id,
        rule: op.input["rule_id"]
            .as_i64()
            .ok_or("the firewall Operation names no rule")?,
        removes: op.kind == REMOVE,
    })
}

async fn carry_out(state: &AppState, node: &str, change: Change) -> JobResult {
    let rule = fdb::get(node, change.rule)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            JobError::coded(
                "firewall_rule.not_found",
                format_args!("node {node} has no rule {}", change.rule),
            )
        })?;
    let (answer, held, revision) = match snapshot::change(state, node, &change).await? {
        Changed::Protected => {
            refresh(state, node).await;
            return Ok(json!({"rule_id": null, "outcome": "rule_exists", "protected": true}));
        }
        Changed::Applied {
            answer,
            held,
            revision,
        } => (answer, held, revision),
    };
    let drift = refresh(state, node).await;
    if change.removes {
        return Ok(json!({
            "rule_id": rule.id,
            "outcome": if held { "removed" } else { "rule_absent" },
            "table": answer["table"],
            "rules": answer["rules"],
            "revision": revision,
        }));
    }
    let changed = answer["changed"].as_bool().unwrap_or(true);
    Ok(json!({
        "rule_id": rule.id,
        "outcome": if changed { "applied" } else { "rule_exists" },
        "table": answer["table"],
        "rules": answer["rules"],
        "revision": revision,
        "drift": drift.get(&rule.id).copied().unwrap_or(drift::UNVERIFIABLE),
    }))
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
