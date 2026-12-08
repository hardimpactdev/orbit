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
//! ran from its journal. A resumed job that stored no plan yet plans from the nodes' next reports.
//!
//! A node with the `websocket` role that is not yet `active` (for example `failed`) or owes the current app registry
//! revision ([`crate::db::websockets::node_confirms_current`]) also takes it (`websocket.registry_apply`), whether or
//! not its other items match, and `websocket` is recorded `active` only after `websocket.registry_apply` succeeds.
//!
//! A node whose fresh report names another Instance bridge address than its `websocket` record or an active database
//! server holds (the bridge came or went after they started) takes the registry or `database_server.create` again, so
//! they bind the bridge as it is now ([`Rebind`]), also when the caller named only other roles. A node that sends no
//! roles and has such a service, but no fresh report (a resumed job, or one that waited for the agent change on another
//! node first), waits up to [`REPORT_WAIT`] for its next report; without one its converge fails
//! (`node.report_missing`) rather than skip the comparison.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::future::join_all;
use orbit_proto::{
    action, feature, is_singleton_role,
    state::{NodeState, STATE_INTERVAL_SECS},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    Job, JobResult, current_operation, db_err, kind, online, send_order, step_order_id, tools,
};
use crate::{
    AppState,
    converge::{Claim, Desired, Plan, desired_tool, plan},
    db::{self, Operation},
};

/// How long a converge waits for a node's next report: one report interval and a little more (tests wait less for a
/// report that never comes). A resumed converge without a stored plan then plans a node that sent none as one without
/// a fresh report: every item gets work. A node whose bridge binds need a report fails without one
/// ([`Rebind::known`]).
const REPORT_WAIT: Duration = Duration::from_secs(if cfg!(test) {
    3
} else {
    STATE_INTERVAL_SECS + 5
});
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
    // Each node's `node.converge`, `tool.converge` and `websocket.registry_apply` orders, whether it needs them or not.
    let orders: Vec<Orders> = (0..targets.len())
        .map(|i| Orders {
            roles: step_order_id(action::NODE_CONVERGE, &format!("node-{i}")),
            tools: step_order_id(action::TOOL_CONVERGE, &format!("node-{i}")),
            registry: step_order_id(action::WEBSOCKET_REGISTRY_APPLY, &format!("node-{i}")),
        })
        .collect();
    let mut prepared = plans(&state, &targets, full, resumed).await?;
    let mut seen_singletons: HashMap<String, String> = HashMap::new();
    for (target, entry) in targets.iter().zip(&mut prepared) {
        if entry.is_err() {
            continue;
        }
        for (role, _) in &target.roles {
            if !is_singleton_role(role) {
                continue;
            }
            if let Some(holder) = seen_singletons.get(role) {
                *entry = Err(format!(
                    "node.role_conflict: Role [{role}] is already assigned to node [{holder}]."
                ));
                break;
            }
            seen_singletons.insert(role.clone(), target.node.clone());
        }
    }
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

/// The ids of a node's orders.
#[derive(Clone)]
struct Orders {
    roles: String,
    tools: String,
    registry: String,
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
        // After a Gateway restart it holds no node report. A node whose stored work sends no roles gets no fresh state
        // from `node.converge`; its rebinds wait for its next report ([`Rebind::known`]).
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

/// Refuses activating or converging any singleton role on `node` while another node holds it
/// (`db::other_role_holder`), using Orbit's `node.role_conflict` error code.
async fn check_singleton_roles(node: &str, roles: &[(String, String)]) -> Result<(), String> {
    for (role, _) in roles {
        if is_singleton_role(role)
            && let Some(holder) = db::other_role_holder(role, node).await.map_err(db_err)?
        {
            return Err(format!(
                "node.role_conflict: Role [{role}] is already assigned to node [{holder}]."
            ));
        }
    }
    Ok(())
}

async fn prepare(state: &AppState, target: &Target, full: bool) -> Result<Prepared, String> {
    let started = Instant::now();
    let Some(node) = db::get_node(&target.node).await.map_err(db_err)? else {
        return Err("node was removed".into());
    };
    check_singleton_roles(&target.node, &target.roles).await?;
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
        role_settings: node.settings.digest(),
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
    check_singleton_roles(&target.node, &target.roles).await?;
    let mut out = json!({
        "status": "unchanged",
        "unchanged": work.unchanged,
        "observed_at": observed_at,
    });
    let websocket = match target
        .roles
        .iter()
        .find(|(role, _)| role == "websocket")
        .map(|(_, status)| status.as_str())
    {
        None => false,
        Some(before) => {
            before != "active"
                || !crate::db::websockets::node_confirms_current(&target.node)
                    .await
                    .map_err(db_err)?
        }
    };
    let ws_activation = if websocket {
        WebsocketActivation::AfterRegistry
    } else {
        WebsocketActivation::Immediate
    };
    let rebind = Rebind::of(state, target).await?;
    if work.is_empty() {
        record_roles(target, &work.unchanged, None, ws_activation).await?;
        if !websocket && rebind.as_ref().is_some_and(Rebind::is_empty) {
            out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
            return Ok(out);
        }
    }
    match online(state, &target.node).await? {
        None => return Err("node was removed".into()),
        Some(false) => return Err("node is offline".into()),
        Some(true) => {}
    }
    let mut rebind = match rebind {
        Some(rebind) => rebind,
        // Without roles no `node.converge` answer brings a fresh state: the next report must.
        None if work.roles.is_empty() => Rebind::known(state, target).await?,
        // Compared below with the state the agent answers.
        None => Rebind::default(),
    };
    if !work.is_empty() || websocket || !rebind.is_empty() {
        out["status"] = json!("converged");
    }
    let mut role_outcomes = None;
    if !work.roles.is_empty() {
        let params = role_params(&state.features(&target.node), target, &work.roles, full).await?;
        let res = send_order(
            state,
            &target.node,
            action::NODE_CONVERGE,
            params,
            orders.roles,
        )
        .await?;
        if let Ok(fresh) = serde_json::from_value::<NodeState>(res["state"].clone())
            && fresh.node == target.node
        {
            state.node_states.record(fresh, Utc::now());
        }
        let failed =
            record_roles(target, &work.unchanged, Some(&res["roles"]), ws_activation).await?;
        out["roles"] = res["roles"].clone();
        if let Some((role, error)) = failed {
            return Err(format!("role {role}: {error}"));
        }
        role_outcomes = Some(res["roles"].clone());
        // The roles may have made or removed the bridge: compare with the state the agent answered.
        rebind = Rebind::known(state, target).await?;
    }
    if !work.tools.is_empty() {
        let ids: Vec<i64> = work.tools.iter().filter_map(|t| t["id"].as_i64()).collect();
        let tools = tools::tools_by_id(&target.node, &ids).await?;
        out["tools"] = tools::converge_tools(state, &target.node, &tools, orders.tools).await?;
    }
    if websocket || rebind.websocket {
        out["registry"] = crate::api::websockets::apply_on_order(
            state.clone(),
            target.node.clone(),
            orders.registry,
        )
        .await
        .map_err(|e| format!("websocket registry: {e}"))?;
        record_websocket_active(target, &work.unchanged, role_outcomes.as_ref()).await?;
    }
    if !rebind.servers.is_empty() {
        let mut rebound = Vec::new();
        for server in &rebind.servers {
            rebound.push(crate::api::databases::rebind_server(state, server).await?);
        }
        out["database_servers"] = json!(rebound);
    }
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}

/// The agent's `node.converge` params for `roles`, the roles of `target` that converge now. Carries the node's database
/// servers when any converge role binds them, and, when `app-dev` converges, each active development Instance's
/// recorded address: the agent pins a running container's unpinned NIC to it, and refuses to pin one that holds
/// another, since Caddy routes to the recorded address. Each goes only to an agent that takes it (`features`): an older
/// agent converges its roles without them, as it always did, so the converge that updates it still runs.
pub(crate) async fn role_params(
    features: &crate::heartbeats::Features,
    target: &Target,
    roles: &[String],
    full: bool,
) -> Result<Value, String> {
    let settings = db::get_node(&target.node)
        .await
        .map_err(db_err)?
        .map(|node| node.settings)
        .unwrap_or_default();
    let mut params = json!({"roles": roles, "full": full, "settings": settings});
    let db_servers = db::databases::list_servers_on_node(&target.node)
        .await
        .map_err(db_err)?;
    let has_database_role = target.roles.iter().any(|(r, _)| r == "database");
    if features.has(feature::CONVERGE_DATABASE_SERVERS)
        && (!db_servers.is_empty()
            || (has_database_role
                && roles
                    .iter()
                    .any(|r| matches!(r.as_str(), "database" | "app-dev" | "app-prod"))))
    {
        params["database_servers"] = json!(
            db_servers
                .iter()
                .map(|s| json!({"slug": s.slug, "driver": s.driver, "port": s.port, "status": s.status}))
                .collect::<Vec<_>>()
        );
    }
    if roles.iter().any(|r| r == "app-dev") && features.has(feature::CONVERGE_INSTANCES) {
        params["instances"] = json!(
            db::instances::development_addresses(&target.node)
                .await
                .map_err(db_err)?
                .into_iter()
                .map(|(id, address)| json!({"id": id, "address": address}))
                .collect::<Vec<_>>()
        );
    }
    Ok(params)
}

/// What still binds another Instance bridge address than the node reports now (its fresh state's `bridge_address`):
/// the bridge came or went after Reverb's listener or a database server started.
#[derive(Default)]
struct Rebind {
    /// Reverb's listener: the node's `websocket` record holds another bridge address.
    websocket: bool,
    /// Active database servers that record another bridge address.
    servers: Vec<db::databases::Server>,
}

impl Rebind {
    /// What needs a rebind, or `None` when the node has Reverb's listener or an active database server but no fresh
    /// report to compare their bridge address with.
    async fn of(state: &AppState, target: &Target) -> Result<Option<Self>, String> {
        // The node's websocket role, whether or not the caller scoped the converge to it.
        let has_websocket = target.roles.iter().any(|(role, _)| role == "websocket")
            || db::get_role(&target.node, "websocket")
                .await
                .map_err(db_err)?
                .is_some_and(|r| r.status == "active");
        let listener = if has_websocket {
            crate::db::websockets::node_record(&target.node)
                .await
                .map_err(db_err)?
        } else {
            None
        };
        let servers: Vec<db::databases::Server> = db::databases::list_servers_on_node(&target.node)
            .await
            .map_err(db_err)?
            .into_iter()
            .filter(|s| s.status == "active")
            .collect();
        if listener.is_none() && servers.is_empty() {
            return Ok(Some(Self::default()));
        }
        let Some(observed) = state.node_states.fresh(&target.node, Utc::now()) else {
            return Ok(None);
        };
        let bridge = observed.bridge_address.as_deref();
        Ok(Some(Self {
            websocket: listener.is_some_and(|r| r.bridge_address.as_deref() != bridge),
            servers: servers
                .into_iter()
                .filter(|s| s.bridge_address.as_deref() != bridge)
                .collect(),
        }))
    }

    /// [`Self::of`], after waiting up to [`REPORT_WAIT`] for the node's next report when it has none; fails
    /// (`node.report_missing`) when none comes, so a rebind is never dropped unseen.
    async fn known(state: &AppState, target: &Target) -> Result<Self, String> {
        if let Some(rebind) = Self::of(state, target).await? {
            return Ok(rebind);
        }
        wait_for_reports(state, std::slice::from_ref(target)).await;
        Self::of(state, target).await?.ok_or_else(|| {
            format!(
                "node.report_missing: the node sent no report within {}s, so its Instance bridge binds were not \
                 compared; converge it again",
                REPORT_WAIT.as_secs()
            )
        })
    }

    fn is_empty(&self) -> bool {
        !self.websocket && self.servers.is_empty()
    }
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

/// Whether `record_roles` activates `websocket` right away or leaves its activation until
/// `websocket.registry_apply` succeeds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WebsocketActivation {
    Immediate,
    AfterRegistry,
}

/// Persists a role status change, guarding singleton activations against concurrent holders.
async fn set_role_status(node: &str, role: &str, before: &str, status: &str) -> Result<(), String> {
    if status == before {
        return Ok(());
    }
    let now = Utc::now();
    if status == "active" && is_singleton_role(role) {
        let conflict: Option<String> = laravel::db::transaction(async |_| {
            if let Some(holder) = db::other_role_holder(role, node).await? {
                return Ok(Some(holder));
            }
            db::set_role(node, role, status, now).await?;
            Ok(None)
        })
        .await
        .map_err(db_err)?;
        if let Some(holder) = conflict {
            return Err(format!(
                "node.role_conflict: Role [{role}] is already assigned to node [{holder}]."
            ));
        }
    } else {
        db::set_role(node, role, status, now)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// Promotes `websocket` to `active` after `apply_on_order` confirms the registry, using the same
/// singleton check as [`record_roles`].
async fn record_websocket_active(
    target: &Target,
    unchanged: &[String],
    outcomes: Option<&Value>,
) -> Result<(), String> {
    let Some((_, before)) = target.roles.iter().find(|(role, _)| role == "websocket") else {
        return Ok(());
    };
    let ready = unchanged.iter().any(|item| item == "role:websocket")
        || matches!(
            outcomes.and_then(|o| o["websocket"]["status"].as_str()),
            Some("converged" | "unchanged")
        );
    if ready {
        set_role_status(&target.node, "websocket", before, "active").await?;
    }
    Ok(())
}

/// Records each role's status after a converge: a role that is in sync or converged is active;
/// a role that failed stays active when it was, else it is failed. A role the agent did not reach
/// keeps its status. Under [`WebsocketActivation::AfterRegistry`], promoting `websocket` to
/// `active` is deferred until `websocket.registry_apply` succeeds (failures are still recorded).
/// Returns the failed role and its error.
async fn record_roles(
    target: &Target,
    unchanged: &[String],
    outcomes: Option<&Value>,
    ws_activation: WebsocketActivation,
) -> Result<Option<(String, String)>, String> {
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
        if role == "websocket"
            && ws_activation == WebsocketActivation::AfterRegistry
            && status == "active"
        {
            continue;
        }
        set_role_status(&target.node, role, before, status).await?;
    }
    Ok(failed)
}
