//! `node.converge`: one node, a list of nodes or every node, one request per node per action.
//!
//! For each node the Gateway compares the node's reported state with what it should have
//! ([`crate::converge::plan`]) and sends work only for the items that differ: one `node.converge`
//! action with the roles, then one `tool.converge` action with the Tools. A node whose items all
//! match gets no request. Nodes run concurrently, except that a change of the agent Tool goes to
//! one node first: the rest follow only when that node runs the new agent and passed its checks.
//! Each request has the role action timeout as its deadline, so the gather ends within it.

use std::time::Instant;

use chrono::Utc;
use futures::future::join_all;
use orbit_proto::{action, state::NodeState};
use serde_json::{Map, Value, json};

use super::{JobResult, db_err, online, send_action, tools};
use crate::{
    AppState,
    converge::{Claim, Desired, Plan, desired_tool, plan},
    db,
};

/// One node to converge: its desired roles with the status each had at admission, and whether its
/// Tools converge.
#[derive(Debug, Clone)]
pub struct Target {
    pub node: String,
    pub roles: Vec<(String, String)>,
    /// Whether the node's Tools converge too (not when the caller named roles).
    pub tools: bool,
}

/// Whether a node's work changes its agent Tool.
fn changes_agent(work: &Plan) -> bool {
    work.tools
        .iter()
        .any(|t| t["manager"] == db::tools::AGENT_MANAGER)
}

/// Converges `targets`. `claim` holds the nodes until the job ends.
pub async fn run(state: AppState, targets: Vec<Target>, full: bool, claim: Claim) -> JobResult {
    let started = Instant::now();
    let prepared = join_all(targets.iter().map(|t| prepare(&state, t, full))).await;
    let mut results: Vec<Option<Result<Value, String>>> = vec![None; targets.len()];
    let mut ready = Vec::new();
    for (i, p) in prepared.into_iter().enumerate() {
        match p {
            Ok(p) => ready.push((i, p)),
            Err(e) => results[i] = Some(Err(e)),
        }
    }
    // An agent change goes to one node first; the rest wait for it.
    let agent_nodes = ready.iter().filter(|(_, p)| changes_agent(&p.work)).count();
    if agent_nodes > 1 {
        let at = ready
            .iter()
            .position(|(_, p)| changes_agent(&p.work))
            .expect("counted above");
        let (i, first) = ready.remove(at);
        let out = apply(&state, &targets[i], first, full).await;
        let canary_failed = out.is_err();
        results[i] = Some(out);
        if canary_failed {
            ready.retain(|(j, p)| {
                let held = changes_agent(&p.work);
                if held {
                    results[*j] = Some(Err(format!(
                        "not converged: the agent change failed on node {} first",
                        targets[i].node
                    )));
                }
                !held
            });
        }
    }
    let rest = join_all(ready.into_iter().map(|(i, p)| {
        let target = &targets[i];
        let state = &state;
        async move { (i, apply(state, target, p, full).await) }
    }))
    .await;
    for (i, out) in rest {
        results[i] = Some(out);
    }
    drop(claim);
    let mut nodes = Map::new();
    let mut failures = Vec::new();
    for (target, result) in targets.iter().zip(results) {
        match result.expect("every target has a result") {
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

/// A node's work, decided before anything is sent.
struct Prepared {
    started: Instant,
    work: Plan,
    observed_at: Option<chrono::DateTime<Utc>>,
}

async fn prepare(state: &AppState, target: &Target, full: bool) -> Result<Prepared, String> {
    let started = Instant::now();
    let tools = if target.tools {
        db::tools::list(&target.node).await.map_err(db_err)?
    } else {
        Vec::new()
    };
    let desired = Desired {
        roles: target.roles.iter().map(|(r, _)| r.clone()).collect(),
        tools: tools
            .iter()
            .filter_map(|t| desired_tool(t).map(|d| (d, json!({"id": t.id, "manager": t.manager}))))
            .collect(),
    };
    let observed = state.node_states.fresh(&target.node, Utc::now());
    Ok(Prepared {
        started,
        work: plan(&desired, observed.as_ref(), full),
        observed_at: observed.as_ref().map(|s| s.observed_at),
    })
}

async fn apply(
    state: &AppState,
    target: &Target,
    p: Prepared,
    full: bool,
) -> Result<Value, String> {
    let Prepared {
        started,
        work,
        observed_at,
    } = p;
    let mut out = json!({
        "status": "unchanged",
        "unchanged": work.unchanged,
        "observed_at": observed_at,
    });
    if work.is_empty() {
        record_roles(target, &work.unchanged, None).await?;
        // The vpn phase runs on a node that is online now; an unchanged node is not waited for.
        let node = db::get_node(&target.node).await.map_err(db_err)?;
        if node.is_some_and(|n| super::is_online(n.last_seen, Utc::now())) {
            out["vpn"] = vpn_phase(state, &target.node).await?;
        }
        out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
        return Ok(out);
    }
    match online(state, &target.node).await? {
        None => return Err("node was removed".into()),
        Some(false) => return Err("node is offline".into()),
        Some(true) => {}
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
        let ids: Vec<i64> = work.tools.iter().filter_map(|t| t["id"].as_i64()).collect();
        let tools = tools::tools_by_id(&target.node, &ids).await?;
        out["tools"] = tools::converge_tools(state, &target.node, &tools).await?;
    }
    out["vpn"] = vpn_phase(state, &target.node).await?;
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}

/// The vpn phase: the node's tunnel and split DNS (`node.wireguard_converge`), or the whole hub on the vpn node. A node
/// that lost its key gets a new pair here, and the hub its new key.
async fn vpn_phase(state: &AppState, node: &str) -> Result<Value, String> {
    crate::vpn::converge_node(state, node)
        .await
        .map_err(|e| format!("vpn: {e}"))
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
