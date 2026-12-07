//! `node.converge` and `fleet.converge`: every target node at once, one request per node.
//!
//! For each node the Gateway compares the node's reported state with what it should have
//! ([`crate::converge::plan`]) and sends work only for the items that differ: one `node.converge`
//! action with the roles, then one `tool.converge` action with the Tools. A node whose items all
//! match gets no request. All nodes run concurrently; each request has the role action timeout as
//! its deadline, so the gather ends within it.

use std::time::Instant;

use chrono::Utc;
use futures::future::join_all;
use orbit_proto::{action, state::NodeState};
use serde_json::{Map, Value, json};

use super::{JobResult, db_err, is_online, send_action};
use crate::{
    AppState,
    converge::{Claim, Desired, plan},
    db,
};

/// One node to converge: its desired roles and the status each had at admission.
#[derive(Debug, Clone)]
pub struct Target {
    pub node: String,
    pub roles: Vec<(String, String)>,
}

/// Converges `targets` concurrently. `claim` holds the nodes until the job ends.
pub async fn run(state: AppState, targets: Vec<Target>, full: bool, claim: Claim) -> JobResult {
    let started = Instant::now();
    let results = join_all(targets.iter().map(|t| converge_node(&state, t, full))).await;
    drop(claim);
    let mut nodes = Map::new();
    let mut failures = Vec::new();
    for (target, result) in targets.iter().zip(results) {
        match result {
            Ok(out) => {
                nodes.insert(target.node.clone(), out);
            }
            Err(err) => failures.push(format!("{}: {err}", target.node)),
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    Ok(json!({
        "nodes": nodes,
        "duration_ms": started.elapsed().as_millis() as u64,
    }))
}

async fn converge_node(state: &AppState, target: &Target, full: bool) -> Result<Value, String> {
    let started = Instant::now();
    let desired = Desired {
        roles: target.roles.iter().map(|(r, _)| r.clone()).collect(),
        // The Tool family records which Tools a node should have; until it does, a node has none
        // (dev/converge-contract.md).
        tools: Vec::new(),
    };
    let observed = state.node_states.fresh(&target.node, Utc::now());
    let work = plan(&desired, observed.as_ref(), full);
    let mut out = json!({
        "status": "unchanged",
        "unchanged": work.unchanged,
        "observed_at": observed.as_ref().map(|s| s.observed_at),
    });
    if work.is_empty() {
        record_roles(target, &work.unchanged, None).await?;
        out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
        return Ok(out);
    }
    let node = db::get_node(&target.node)
        .await
        .map_err(db_err)?
        .ok_or("node was removed")?;
    if !is_online(node.last_seen, Utc::now()) {
        return Err("node is offline".into());
    }
    out["status"] = json!("converged");
    if !work.roles.is_empty() {
        let res = send_action(
            state,
            &target.node,
            action::NODE_CONVERGE,
            json!({"roles": work.roles, "full": full}),
        )
        .await?;
        if let Ok(fresh) = serde_json::from_value::<NodeState>(res["state"].clone())
            && fresh.node == target.node
        {
            state.node_states.record(fresh, Utc::now());
        }
        let failed = record_roles(target, &work.unchanged, Some(&res["roles"])).await?;
        out["roles"] = res["roles"].clone();
        if let Some((role, error)) = failed {
            return Err(format!("role {role}: {error}"));
        }
    }
    if !work.tools.is_empty() {
        out["tools"] = send_action(
            state,
            &target.node,
            action::TOOL_CONVERGE,
            json!({"tools": work.tools}),
        )
        .await?;
    }
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}

/// Records each role's status after a converge: a role that is in sync or converged is active;
/// a role that failed stays active when it was, else it is failed. A role the agent did not reach
/// keeps its status. Returns the failed role and its error.
async fn record_roles(
    target: &Target,
    unchanged: &[String],
    outcomes: Option<&Value>,
) -> Result<Option<(String, String)>, String> {
    let now = Utc::now();
    let mut failed = None;
    for (role, before) in &target.roles {
        let status = match outcomes.map(|o| &o[role]) {
            _ if unchanged.contains(&format!("role:{role}")) => "active",
            Some(o) if o["status"] == "converged" || o["status"] == "unchanged" => "active",
            Some(o) if o["status"] == "failed" => {
                failed = Some((
                    role.clone(),
                    o["error"].as_str().unwrap_or("failed").to_string(),
                ));
                if before == "active" {
                    "active"
                } else {
                    "failed"
                }
            }
            _ => continue,
        };
        if status != before {
            db::set_role(&target.node, role, status, now)
                .await
                .map_err(db_err)?;
        }
    }
    Ok(failed)
}
