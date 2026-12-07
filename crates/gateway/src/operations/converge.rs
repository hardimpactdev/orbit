//! `node.converge`: one node, a list of nodes or every node, one request per node per action.
//!
//! For each node the Gateway compares the node's reported state with what it should have
//! ([`crate::converge::plan`]) and sends work only for the items that differ: one `node.converge`
//! action with the roles, then one `tool.converge` action with the Tools. A node whose items all
//! match gets no request. Nodes run concurrently, except that a change of the agent Tool goes to
//! one node first: the rest follow only when that node runs the new agent and passed its checks.
//! Each request has the role action timeout as its deadline, so the gather ends within it.
//!
//! The plans come from node reports the Gateway keeps only in memory, so the job stores them with its Operation before
//! it sends anything ([`db::put_operation_plan`]), and takes two order ids per node up front, in node order. After a
//! Gateway restart the job ([`resume`]) sends the stored work under the same ids: the agent answers an order it already
//! ran from its journal. A resumed job that stored no plan yet waits for the nodes' next reports first.
//!
//! A websocket node that owes the current app registry revision ([`crate::db::websockets::owing`]) also takes it
//! (`websocket.registry_apply`), whether or not its other items match, so a node that missed an app change serves it.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::future::join_all;
use orbit_proto::{
    action,
    state::{NodeState, STATE_INTERVAL_SECS},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    Job, JobResult, current_operation, db_err, kind, next_orders, online, send_order, tools,
};
use crate::{
    AppState,
    converge::{Claim, Desired, MetTool, Plan, desired_tools, plan},
    db::{self, Operation},
};

/// How long a resumed converge without a stored plan waits for each node's next report: one report interval and a
/// little more. A node that sends none is planned as one without a fresh report: every item gets work.
const REPORT_WAIT: Duration = Duration::from_secs(STATE_INTERVAL_SECS + 5);
const REPORT_POLL: Duration = Duration::from_secs(1);

/// One node to converge: its desired roles with the status each had at admission, and whether its
/// Tools converge.
#[derive(Debug, Clone)]
pub struct Target {
    pub node: String,
    pub roles: Vec<(String, String)>,
    /// Whether the node's Tools converge too (not when the caller named roles).
    pub tools: bool,
}

impl Target {
    /// What converging `node` converges now: its roles (only those in `scope` when given) with their status, and its
    /// Tools unless the caller named roles.
    pub fn of(node: &db::Node, scope: Option<&[String]>) -> Self {
        Self {
            node: node.name.clone(),
            roles: node
                .roles
                .iter()
                .filter(|r| scope.is_none_or(|s| s.contains(&r.role)))
                .map(|r| (r.role.clone(), r.status.clone()))
                .collect(),
            tools: scope.is_none(),
        }
    }
}

/// Whether a node's work changes its agent Tool.
fn changes_agent(work: &Plan) -> bool {
    work.tools
        .iter()
        .any(|t| t["manager"] == db::tools::AGENT_MANAGER)
}

/// Converges `targets`. `claim` holds the nodes until the job ends. `resumed` is a run after a Gateway restart.
pub async fn run(
    state: AppState,
    targets: Vec<Target>,
    full: bool,
    resumed: bool,
    claim: Claim,
) -> JobResult {
    let started = Instant::now();
    // Each node's `node.converge` and `tool.converge` orders, whether it needs them or not.
    let mut orders = next_orders(2 * targets.len()).into_iter();
    let orders: Vec<Orders> = targets
        .iter()
        .map(|_| Orders {
            roles: orders.next().expect("two per node"),
            tools: orders.next().expect("two per node"),
        })
        .collect();
    let prepared = plans(&state, &targets, full, resumed).await?;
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
        let out = apply(&state, &targets[i], first, full, orders[i].clone()).await;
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
        let orders = orders[i].clone();
        async move { (i, apply(state, target, p, full, orders).await) }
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

/// The ids of a node's two orders.
#[derive(Clone)]
struct Orders {
    roles: String,
    tools: String,
}

/// A node's work, decided before anything is sent.
struct Prepared {
    started: Instant,
    work: Plan,
    observed_at: Option<DateTime<Utc>>,
}

/// A node's plan as its Operation stores it.
#[derive(Serialize, Deserialize)]
struct Stored {
    work: Plan,
    observed_at: Option<DateTime<Utc>>,
}

/// Each target's work: the plan the Operation stored, or a new one, stored before anything is sent. A node without a
/// stored plan failed to plan and got nothing, so it plans again.
async fn plans(
    state: &AppState,
    targets: &[Target],
    full: bool,
    resumed: bool,
) -> Result<Vec<Result<Prepared, String>>, String> {
    let operation = current_operation();
    let stored = match operation {
        Some(id) => db::operation_plan(id).await.map_err(db_err)?,
        None => None,
    };
    if let Some(stored) = stored {
        let mut out = Vec::new();
        for target in targets {
            out.push(
                match serde_json::from_value::<Stored>(stored["nodes"][&target.node].clone()) {
                    Ok(s) => Ok(Prepared {
                        started: Instant::now(),
                        work: s.work,
                        observed_at: s.observed_at,
                    }),
                    Err(_) => prepare(state, target, full).await,
                },
            );
        }
        return Ok(out);
    }
    if resumed {
        wait_for_reports(state, targets).await;
    }
    let prepared = join_all(targets.iter().map(|t| prepare(state, t, full))).await;
    if let Some(id) = operation {
        let nodes: Map<String, Value> = targets
            .iter()
            .zip(&prepared)
            .filter_map(|(t, p)| {
                let p = p.as_ref().ok()?;
                let stored = Stored {
                    work: p.work.clone(),
                    observed_at: p.observed_at,
                };
                Some((t.node.clone(), serde_json::to_value(stored).ok()?))
            })
            .collect();
        db::put_operation_plan(id, &json!({"nodes": nodes}))
            .await
            .map_err(db_err)?;
    }
    Ok(prepared)
}

/// Waits until every target has a fresh report, or [`REPORT_WAIT`] passed.
async fn wait_for_reports(state: &AppState, targets: &[Target]) {
    let deadline = tokio::time::Instant::now() + REPORT_WAIT;
    while targets
        .iter()
        .any(|t| state.node_states.fresh(&t.node, Utc::now()).is_none())
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(REPORT_POLL).await;
    }
}

async fn prepare(state: &AppState, target: &Target, full: bool) -> Result<Prepared, String> {
    let started = Instant::now();
    if db::get_node(&target.node).await.map_err(db_err)?.is_none() {
        return Err("node was removed".into());
    }
    let tools = if target.tools {
        db::tools::list(&target.node).await.map_err(db_err)?
    } else {
        Vec::new()
    };
    let desired = Desired {
        roles: target.roles.iter().map(|(r, _)| r.clone()).collect(),
        tools: desired_tools(&tools),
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
    orders: Orders,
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
    let websocket = target.roles.iter().any(|(role, _)| role == "websocket")
        && crate::db::websockets::owing()
            .await
            .map_err(db_err)?
            .contains(&target.node);
    if work.is_empty() {
        record_roles(target, &work.unchanged, None).await?;
        settle_tools(&target.node, &work.met_tools).await?;
        if !websocket {
            out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
            return Ok(out);
        }
    }
    match online(state, &target.node).await? {
        None => return Err("node was removed".into()),
        Some(false) => return Err("node is offline".into()),
        Some(true) => {}
    }
    if !work.is_empty() {
        out["status"] = json!("converged");
        record_roles(target, &work.unchanged, None).await?;
        settle_tools(&target.node, &work.met_tools).await?;
    }
    if !work.roles.is_empty() {
        let res = send_order(
            state,
            &target.node,
            action::NODE_CONVERGE,
            json!({"roles": work.roles, "full": full}),
            orders.roles,
        )
        .await?;
        if let Ok(fresh) = serde_json::from_value::<NodeState>(res["state"].clone())
            && fresh.node == target.node
        {
            state.node_states.record(fresh, Utc::now());
        }
        let failed = record_roles(target, &[], Some(&res["roles"])).await?;
        out["roles"] = res["roles"].clone();
        if let Some((role, error)) = failed {
            return Err(format!("role {role}: {error}"));
        }
    }
    if !work.tools.is_empty() {
        let ids: Vec<i64> = work.tools.iter().filter_map(|t| t["id"].as_i64()).collect();
        let tools = tools::tools_by_id(&target.node, &ids).await?;
        out["tools"] = tools::converge_tools(state, &target.node, &tools, orders.tools).await?;
    }
    if websocket {
        out["registry"] = crate::api::websockets::apply_on(state.clone(), target.node.clone())
            .await
            .map_err(|e| format!("websocket registry: {e}"))?;
    }
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}

/// The job of a running `node.converge`, rebuilt after a Gateway restart: its nodes and roles from the records, its plans
/// from the Operation ([`plans`]). It holds the nodes again until it ends; none when one is held.
pub fn resume(state: &AppState, op: &Operation) -> Option<Job> {
    if op.kind != kind::NODE_CONVERGE {
        return None;
    }
    let full = op.input["full"].as_bool()?;
    let (names, scope): (Vec<String>, Option<Vec<String>>) =
        if op.node == crate::api::converge::MANY {
            (
                serde_json::from_value(op.input["nodes"].clone()).ok()?,
                None,
            )
        } else {
            (
                vec![op.node.clone()],
                serde_json::from_value(op.input["roles"].clone()).ok()?,
            )
        };
    let claim = state.node_locks.claim(&names).ok()?;
    let state = state.clone();
    Some(Box::pin(async move {
        let mut targets = Vec::new();
        for name in names {
            targets.push(match db::get_node(&name).await.map_err(db_err)? {
                Some(node) => Target::of(&node, scope.as_deref()),
                // Its plan fails: the node was removed.
                None => Target {
                    node: name,
                    roles: Vec::new(),
                    tools: false,
                },
            });
        }
        run(state, targets, full, true, claim).await
    }))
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
                let detail = o["error"].as_str().unwrap_or("failed");
                let message = match o["error_code"].as_str() {
                    Some(code) if !detail.starts_with(&format!("{code}:")) => {
                        format!("{code}: {detail}")
                    }
                    _ => detail.to_string(),
                };
                failed = Some((role.clone(), message));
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

/// Settles each owned Tool whose desired state the node's report already met: records it
/// installed at the observed version and clears any failure, unless the record already matches.
async fn settle_tools(node: &str, met: &[MetTool]) -> Result<(), String> {
    if met.is_empty() {
        return Ok(());
    }
    let current = db::tools::list(node).await.map_err(db_err)?;
    let now = Utc::now();
    for item in met {
        let Some(tool) = current.iter().find(|t| t.id == item.id) else {
            continue;
        };
        if !tool.owned || tool.withdrawn() || tool.status == "removing" {
            continue;
        }
        if tool
            .desired_version
            .as_deref()
            .is_some_and(|want| want != item.version)
        {
            continue;
        }
        let settled = tool.status == "installed"
            && tool.installed_version.as_deref() == Some(item.version.as_str())
            && tool.failed_operation.is_none();
        if !settled {
            db::tools::set_installed(tool.id, Some(&item.version), now)
                .await
                .map_err(db_err)?;
        }
    }
    Ok(())
}
