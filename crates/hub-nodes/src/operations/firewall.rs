//! `firewall.allow`, `firewall.deny` and `firewall.remove`: one rule to the node's agent, then the node's table read
//! back with `firewall.list` so each rule's drift is recorded. [`audit`] reads `firewall.audit` and stores nothing.
//!
//! The agent's answers map as its contract gives them: `changed: false` on an allow or deny is `rule_exists` (the table
//! already held the rule), `removed: false` on a remove is `rule_absent` (already gone, a success). A refusal or failure
//! marks the rule `failed` with its `firewall_rule.*` code ([`crate::firewall::error`]).

use crate::operations::JobError;

use chrono::Utc;
use orbit_proto::{
    action,
    firewall::{IdentityInput, Mutation, Report, RuleInput, audit::Audit},
    rpc::{Call, FirewallAudit, FirewallList},
};
use serde_json::{Value, json};

use super::{JobResult, call, db_err, node_liveness, require_online, send_action};
use crate::{
    AppState,
    db::firewall::{self as fdb, drift, status},
    firewall,
    presence::Liveness,
};

pub use orbit_hub_core::operations::kinds::firewall::ALLOW;
pub use orbit_hub_core::operations::kinds::firewall::DENY;
pub use orbit_hub_core::operations::kinds::firewall::REMOVE;

/// The kind of a rule's create: `firewall.allow` or `firewall.deny`.
pub fn create_kind(rule_action: &str) -> &'static str {
    if rule_action == "deny" { DENY } else { ALLOW }
}

/// The job of a firewall Operation, by kind.
pub async fn job(state: AppState, kind: String, node: String, rule_id: i64) -> JobResult {
    let result = match kind.as_str() {
        REMOVE => remove(state, node.clone(), rule_id).await,
        _ => ensure(state, node.clone(), rule_id).await,
    };
    crate::extensions::firewall_changed(node);
    result
}

async fn load(node: &str, id: i64) -> Result<fdb::Rule, JobError> {
    fdb::get(node, id).await.map_err(db_err)?.ok_or_else(|| {
        JobError::coded(
            "firewall_rule.not_found",
            format_args!("node {node} has no rule {id}"),
        )
    })
}

/// Runs one action on the node; a refusal marks the rule `failed` and answers the mapped error.
async fn send(state: &AppState, rule: &fdb::Rule, kind: &str, params: Value) -> JobResult {
    let out = match require_online(state, &rule.node).await {
        Ok(()) => send_action(state, &rule.node, kind, params).await,
        Err(e) => Err(JobError::coded("node.offline", e)),
    };
    match out {
        Ok(out) => Ok(out),
        Err(e) => {
            let error = firewall::rule_failure(e);
            fdb::set_status(rule.id, status::FAILED, Some(error.code()), Utc::now())
                .await
                .map_err(db_err)?;
            Err(error)
        }
    }
}

/// `firewall.allow` or `firewall.deny`: the rule becomes `active`, or `failed`.
async fn ensure(state: AppState, node: String, id: i64) -> JobResult {
    let rule = load(&node, id).await?;
    let kind = if rule.action == "deny" {
        action::FIREWALL_DENY
    } else {
        action::FIREWALL_ALLOW
    };
    let input = Mutation {
        rule: RuleInput {
            id: u64::try_from(rule.id)
                .map_err(|e| JobError::coded("firewall_rule.input_invalid", format_args!("{e}")))?,
            port: rule.port.clone(),
            protocol: rule.protocol.clone(),
            source: rule.source.clone(),
        },
    };
    let out = send(&state, &rule, kind, json!(input)).await?;
    if out["protected"] == true {
        fdb::delete(rule.id).await.map_err(db_err)?;
        refresh(&state, &node).await;
        return Ok(json!({"rule_id": null, "outcome": "rule_exists", "protected": true}));
    }
    fdb::set_status(rule.id, status::ACTIVE, None, Utc::now())
        .await
        .map_err(db_err)?;
    let changed = out["changed"].as_bool().unwrap_or(true);
    let drift = refresh(&state, &node).await;
    Ok(json!({
        "rule_id": rule.id,
        "outcome": if changed { "applied" } else { "rule_exists" },
        "table": out["table"],
        "rules": out["rules"],
        "drift": drift.get(&rule.id).copied().unwrap_or(drift::UNVERIFIABLE),
    }))
}

/// `firewall.remove`: the record goes once the agent removed the rule, or found it already gone.
async fn remove(state: AppState, node: String, id: i64) -> JobResult {
    let rule = load(&node, id).await?;
    let input = Mutation {
        rule: IdentityInput {
            port: rule.port.clone(),
            protocol: rule.protocol.clone(),
            source: rule.source.clone(),
        },
    };
    let out = send(&state, &rule, action::FIREWALL_REMOVE, json!(input)).await?;
    fdb::delete(rule.id).await.map_err(db_err)?;
    let removed = out["removed"].as_bool().unwrap_or(true);
    refresh(&state, &node).await;
    Ok(json!({
        "rule_id": rule.id,
        "outcome": if removed { "removed" } else { "rule_absent" },
        "table": out["table"],
        "rules": out["rules"],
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
