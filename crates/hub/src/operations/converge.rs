//! `node.converge`: one node, a list of nodes or every node, one request per node per action.
//!
//! For each node the Hub compares the node's reported state with what it should have
//! ([`crate::converge::plan`]) and sends work only for the items that differ: one `node.converge`
//! action with the roles, then one `tool.converge` action with the Tools. A node whose items all
//! match gets no request. Nodes run concurrently, except that a change of the agent Tool goes to
//! one node first. Active orders defer that node and pass the canary to the next candidate.
//! The rest follow only when the canary runs the new agent and passes its checks. A node whose work
//! converges `nats` reloads the broker every order travels through, so it goes alone, after every other node, one
//! broker host at a time; a broker that is in sync gets no order and no reload. The Hub's serving host
//! always converges alone last, after every other non-deferred node has succeeded.
//! Each request has the role action timeout as its deadline, so the gather ends within it.
//!
//! The plans come from the node states in the node state bucket, so the job records them as its `plan` step before it
//! sends anything (they hold no secret), and takes its order ids per node up front, in node order. After a Hub
//! restart the job ([`resume`]) sends the recorded work under the same ids: the agent answers an order it already ran
//! from its journal. A resumed job that recorded no plan yet plans from the states the Hub seeded from the bucket
//! at start.
//!
//! A node with a missing websocket listener configures it before the role becomes active.
//!
//! A node whose fresh report names another Instance bridge address than its `websocket` record or an active database
//! server holds (the bridge came or went after they started) takes the registry or `database_server.create` again, so
//! they bind the bridge as it is now ([`Rebind`]), also when the caller named only other roles. A node with such a
//! service but no state in the bucket binds them all again rather than skip the comparison.

use crate::operations::JobError;

use std::collections::HashMap;
use std::time::Instant;

use chrono::{DateTime, Utc};
use futures::future::join_all;
use orbit_hub_core::{development_mail, operations::cluster_routes::RouteChanges};
use orbit_proto::{
    action,
    firewall::PolicyMode,
    is_singleton_role, ownership_name,
    server_binary::{BinaryPin, Server},
    state::NodeState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    Job, JobResult, Resumed, db_err, kind, load_step, online, record_step, send_order,
    step_order_id, tools,
};
use crate::{
    AppState,
    api::routes::mailpit,
    converge::{Desired, MetTool, Plan, agent_in_sync, desired_tool, desired_tools, plan},
    db::{self, Operation},
    locks::{Claim, Key, ResourceKind},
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

impl Target {
    /// What converging `node` converges now: its roles (only those in `scope` when given) with their status, and its
    /// Tools unless the caller named roles.
    pub fn of(node: &db::Node, scope: Option<&[String]>) -> Self {
        Self {
            node: node.name.clone(),
            roles: node
                .roles
                .iter()
                // A scope names public roles; one stored before the Hub's role was renamed may name its former one.
                .filter(|r| {
                    scope.is_none_or(|scope| {
                        scope
                            .iter()
                            .any(|role| ownership_name(role) == ownership_name(&r.role))
                    })
                })
                .map(|r| (r.role.clone(), r.status.clone()))
                .collect(),
            tools: scope.is_none(),
        }
    }
}

/// Converges `node`'s app roles when the PHP and Bun minors it last reported differ from the ones its Instances run
/// ([`crate::converge::runtimes`]) and `arriving` runs, or when it holds another set of provider CLIs than the approved
/// one, so an Instance create, deploy or transfer finds every minor it selects and starts no agent on withdrawn CLIs:
/// a machine that was offline during a rollout may get work before its own converge. When it still does not run them
/// afterwards, the work is refused. A node that reports the same sets, or holds no app role, gets nothing.
pub fn converge_runtimes<'a>(
    state: &'a AppState,
    node: &'a str,
    arriving: Option<&'a orbit_proto::runtimes::Selection>,
) -> futures::future::BoxFuture<'a, JobResult> {
    Box::pin(async move {
        let Some(n) = db::get_node(node).await.map_err(db_err)? else {
            return Err("node was removed".into());
        };
        let Some(mut runtimes) = crate::converge::runtimes(&n).await.map_err(db_err)? else {
            return Ok(json!({"runtimes": "unchanged"}));
        };
        if let Some(arriving) = arriving {
            runtimes.add(arriving);
        }
        let digest = runtimes.digest();
        let observed = state
            .presence
            .is_online(node)
            .then(|| state.node_states.latest(node))
            .flatten();
        let approved = db::provider_approval::of(node).await.map_err(db_err)?;
        // A report without provider CLIs comes from an agent that manages none.
        let serves = |report: Option<&NodeState>| {
            report
                .and_then(|report| report.provider_clis.as_ref())
                .zip(approved.as_ref())
                .is_none_or(|(clis, set)| clis.serves(set))
        };
        let clis_due = !serves(observed.as_ref());
        if !needs_runtime_converge(observed.as_ref(), &digest) && !clis_due {
            return Ok(json!({"runtimes": "unchanged"}));
        }
        let roles: Vec<String> = n
            .roles
            .iter()
            .filter(|r| {
                r.status != "removing" && crate::converge::APP_ROLES.contains(&r.role.as_str())
            })
            .map(|r| r.role.clone())
            .collect();
        let scope = roles.clone();
        let target = Target::of(&n, Some(&scope));
        let mut params = role_params(
            &target,
            &roles,
            false,
            &state.domain_suffix,
            None,
            &state.github_api,
        )
        .await?;
        params["runtimes"] = json!(runtimes);
        // A rollout that goes back waits for this order: until its answer the last report proves nothing.
        db::provider_approval::sent(node).await?;
        let res = super::send_action(state, node, action::NODE_CONVERGE, params).await?;
        record_converge_receipt(state, node, &res);
        db::provider_approval::settled(node).await?;
        for role in &roles {
            let outcome = &res["roles"][role];
            if outcome["status"] == "failed" {
                return Err(JobError::from_parts(
                    format!(
                        "role {role}: {}",
                        outcome["error"].as_str().unwrap_or("failed")
                    ),
                    outcome["error_code"].as_str().map(str::to_owned),
                    None,
                ));
            }
        }
        // A failed download keeps the earlier CLIs and fails no role, so only the report tells.
        if clis_due && !serves(state.node_states.latest(node).as_ref()) {
            return Err(JobError::coded(
                orbit_proto::provider_cli::INSTALL_FAILED,
                format_args!(
                    "node {node} does not run the approved provider CLIs, so it takes no new work yet"
                ),
            ));
        }
        Ok(json!({"runtimes": "converged", "roles": res["roles"]}))
    })
}

/// Whether a node must converge its runtime set before an Instance names a minor: only when it reports a runtime set
/// digest and that digest differs from `digest`. Other role drift never triggers it (a layout change after an agent
/// upgrade runs with a deliberate `node:converge`, and the agent refuses a selection it does not serve). A node without a
/// fresh report, or whose agent reports no set (it predates versioned runtimes), is left alone.
fn needs_runtime_converge(report: Option<&NodeState>, digest: &str) -> bool {
    report
        .and_then(|r| r.runtimes.as_deref())
        .is_some_and(|reported| reported != digest)
}

/// Whether a node's work converges the `nats` role, which reloads or restarts its broker. An in-sync broker is
/// not in the plan's roles, so it gets no order and no reload.
fn reloads_broker(p: &Prepared) -> bool {
    p.work.roles.iter().any(|role| role == "nats")
}

/// Whether a node's work changes its agent Tool.
fn changes_agent(p: &Prepared) -> bool {
    // Full plans also check the agent Tool when the verified binary already matches.
    !p.agent_already_current
        && p.work
            .tools
            .iter()
            .any(|t| db::tools::is_orbit_or_agent_manager(&t.manager))
}

/// Agent Tool rollout pin deferred while a fleet `node.converge` waits in Hub FIFO behind
/// earlier shared work. Persisted in the Operation's input (non-secret URL + SHA-256 + source) so
/// a Hub restart preserves both the FIFO queue position and the pending pin per Linux architecture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredAgentPin {
    pub sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<db::tools::Release>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_aarch64: Option<db::tools::Release>,
}

impl DeferredAgentPin {
    pub fn release_for(
        &self,
        platform: orbit_hub_core::release_assets::Platform,
    ) -> Option<&db::tools::Release> {
        match platform {
            orbit_hub_core::release_assets::Platform::LinuxX86_64 => self.release.as_ref(),
            orbit_hub_core::release_assets::Platform::LinuxAarch64 => self.linux_aarch64.as_ref(),
            orbit_hub_core::release_assets::Platform::DarwinArm64 => None,
        }
    }
}

/// Converges `targets`. The calling Operation holds their nodes until its outcome is stored,
/// past the post-converge hooks.
#[cfg(test)]
pub async fn run(state: AppState, targets: Vec<Target>, full: bool) -> JobResult {
    run_with_pin(state, targets, full, None, Origin::default()).await
}

/// Who started a converge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Origin {
    /// Fleet release automation, which leaves host Conn Servers to their own worker.
    pub agent_fleet: bool,
    /// An operator, through the API. Only their converge replaces a firewall this Hub never sent
    /// ([`orbit_hub_core::firewall::snapshot::overrule`]).
    pub operator: bool,
}

impl Origin {
    /// Reads the origin from the Operation's input, where admission put it.
    pub fn of(input: &Value) -> Self {
        Self {
            agent_fleet: input["agent_fleet"] == true,
            operator: input["operator"] == true,
        }
    }
}

/// Converges `targets`, applying any deferred fleet agent rollout pin only after exclusive Hub
/// FIFO ownership of every target node has been acquired and before planning or dispatching orders.
pub async fn run_with_pin(
    state: AppState,
    targets: Vec<Target>,
    full: bool,
    deferred_agent_pin: Option<DeferredAgentPin>,
    origin: Origin,
) -> JobResult {
    let started = Instant::now();
    if let Some(pin) = deferred_agent_pin {
        apply_deferred_agent_pin(&targets, &pin).await?;
    }
    // Each node's `node.converge`, `tool.converge` and `websocket.listener` orders, whether it needs them or not.
    let orders: Vec<Orders> = (0..targets.len())
        .map(|i| Orders {
            roles: step_order_id(action::NODE_CONVERGE, &format!("node-{i}")),
            devices: step_order_id(action::DEVICES_CONVERGE, &format!("node-{i}")),
            terminal: step_order_id(
                action::REMOTE_CONTROL_TERMINAL_CONVERGE,
                &format!("node-{i}"),
            ),
            tools: step_order_id(action::TOOL_CONVERGE, &format!("node-{i}")),
            registry: step_order_id(action::WEBSOCKET_LISTENER, &format!("node-{i}")),
            mailpit: format!("mailpit-node-{i}"),
            node_mailpit: format!("node-mailpit-node-{i}"),
        })
        .collect();
    let mut prepared = plans(&state, &targets, full, origin.agent_fleet).await?;
    let mut seen_singletons: HashMap<String, String> = HashMap::new();
    for (target, entry) in targets.iter().zip(&mut prepared) {
        if entry.is_err() {
            continue;
        }
        for (role, _) in &target.roles {
            if !is_singleton_role(role) {
                continue;
            }
            if let Some(holder) = seen_singletons.get(ownership_name(role)) {
                *entry = Err(JobError::coded(
                    "node.role_conflict",
                    format_args!(
                        "Role [{}] is already assigned to node [{holder}].",
                        ownership_name(role)
                    ),
                ));
                break;
            }
            seen_singletons.insert(ownership_name(role).to_owned(), target.node.clone());
        }
    }
    let mut results: Vec<Option<JobResult>> = vec![None; targets.len()];
    let mut ready = Vec::new();
    for (i, p) in prepared.into_iter().enumerate() {
        match p {
            Ok(p) => ready.push((i, p)),
            Err(e) => results[i] = Some(Err(e)),
        }
    }
    let apply_node = |(i, p): (usize, Prepared)| {
        let target = &targets[i];
        let state = &state;
        let orders = orders[i].clone();
        async move {
            // Neither waits for the other's success: the node's own work reports its failure first.
            let terminal = if origin.operator {
                let order = orders.terminal.clone();
                match terminal_turn(state, &target.node).await {
                    Ok(turn) => converge_terminal(state, &target.node, true, order, turn).await,
                    Err(error) => Err(error),
                }
            } else {
                Ok(None)
            };
            let applied = apply(state, target, p, full, origin.operator, orders).await;
            (i, with_terminal(applied, terminal))
        }
    };
    let serving = state.serving_node.as_deref();
    let prior_failure = results.iter().enumerate().find_map(|(i, res)| {
        if serving == Some(targets[i].node.as_str()) {
            return None;
        }
        res.as_ref()?
            .as_ref()
            .err()
            .map(|e| (i, held_by(&targets, i, e)))
    });
    for (i, out) in apply_ready(&targets, serving, prior_failure, ready, apply_node).await {
        results[i] = Some(out);
    }
    finish(&targets, results, started).await
}

async fn apply_ready<F: Future<Output = (usize, JobResult)>>(
    targets: &[Target],
    serving_node: Option<&str>,
    prior_failure: Option<(usize, Value)>,
    ready: Vec<(usize, Prepared)>,
    apply_node: impl Fn((usize, Prepared)) -> F,
) -> impl Iterator<Item = (usize, JobResult)> {
    // The serving host runs the Hub itself and converges alone last.
    let (serving, ready): (Vec<_>, Vec<_>) = ready
        .into_iter()
        .partition(|(i, _)| serving_node == Some(targets[*i].node.as_str()));
    // A broker host reloads `nats-server`, which every other node's orders travel through: it converges alone,
    // after every other node, one broker host at a time.
    let (brokers, ready): (Vec<_>, Vec<_>) =
        ready.into_iter().partition(|(_, p)| reloads_broker(p));
    let (agent_changes, other_nodes): (Vec<_>, Vec<_>) =
        ready.into_iter().partition(|(_, p)| changes_agent(p));
    // A swap refused for active orders never tested the new agent. Keep its failure for
    // the retry and try the next canary alone before releasing the remaining changes.
    let agent_rollout = async {
        let mut changes = agent_changes.into_iter();
        let mut results = Vec::with_capacity(changes.len());
        while let Some(candidate) = changes.next() {
            let (i, result) = apply_node(candidate).await;
            match &result {
                Err(cause) if deferred_for_orders(cause) => results.push((i, result)),
                Err(cause) => {
                    let by = held_by(targets, i, cause);
                    results.push((i, result));
                    results.extend(changes.map(|(j, _)| (j, Err(held(targets, i, &by)))));
                    return (results, Some((i, by)));
                }
                Ok(_) => {
                    results.push((i, result));
                    results.extend(join_all(changes.map(&apply_node)).await);
                    break;
                }
            }
        }
        (results, None)
    };
    let (ordinary, (agent, held_by)) = futures::join!(
        join_all(other_nodes.into_iter().map(&apply_node)),
        agent_rollout
    );
    let mut out: Vec<_> = ordinary.into_iter().chain(agent).collect();
    let mut held_by = held_by;
    for (j, p) in brokers {
        if changes_agent(&p) {
            if let Some((i, cause)) = &held_by {
                out.push((j, Err(held(targets, *i, cause))));
                continue;
            }
            let (j, result) = apply_node((j, p)).await;
            if let Err(cause) = &result
                && !deferred_for_orders(cause)
            {
                held_by = Some((j, self::held_by(targets, j, cause)));
            }
            out.push((j, result));
        } else {
            out.push(apply_node((j, p)).await);
        }
    }
    if !serving.is_empty() {
        let blocker = prior_failure.or(held_by).or_else(|| {
            out.iter().find_map(|(i, res)| match res {
                Err(cause) if cause.code() != HELD && !deferred_for_orders(cause) => {
                    Some((*i, self::held_by(targets, *i, cause)))
                }
                _ => None,
            })
        });
        for (j, p) in serving {
            if let Some((i, cause)) = &blocker {
                out.push((j, Err(held_serving(targets, *i, cause))));
            } else {
                out.push(apply_node((j, p)).await);
            }
        }
    }
    out.into_iter()
}

/// The hold record of a node waiting for node `i`'s failed agent change: it names that node's outcome in this
/// Operation, and nothing else.
fn held_by(targets: &[Target], i: usize, cause: &JobError) -> Value {
    json!({
        "node": targets[i].node,
        "error_code": cause.code(),
        "busy_reason": busy_reason(cause),
    })
}

/// The error of a node held behind node `i`'s failed agent change.
fn held(targets: &[Target], i: usize, held_by: &Value) -> JobError {
    JobError::from(format!(
        "not converged: the agent change failed on node {} first",
        targets[i].node
    ))
    .with_code(HELD)
    .with_details(json!({"held_by": held_by}))
}

/// The error of the serving host held behind another node's failure.
fn held_serving(targets: &[Target], i: usize, held_by: &Value) -> JobError {
    JobError::from(format!(
        "not converged: node {} failed before the serving host",
        targets[i].node
    ))
    .with_code(HELD)
    .with_details(json!({"held_by": held_by}))
}

async fn finish(
    targets: &[Target],
    results: Vec<Option<JobResult>>,
    started: Instant,
) -> JobResult {
    let mut nodes = Map::new();
    let mut converged = Vec::new();
    let mut failures = Vec::new();
    for (target, result) in targets.iter().zip(results) {
        match result.expect("every target has a result") {
            Ok(out) => {
                converged.push(target.node.clone());
                nodes.insert(target.node.clone(), out);
            }
            Err(err) => {
                nodes.insert(target.node.clone(), failed_outcome(&err));
                failures.push(err.map_message(|text| format!("{}: {text}", target.node)));
            }
        }
    }
    join_all(
        converged
            .iter()
            .map(|node| orbit_hub_core::extensions::node_converged(node)),
    )
    .await;
    // A deferred swap must not mask the failure of the replacement canary.
    if let Some(first) = failures
        .iter()
        .find(|err| err.code() != HELD && !deferred_for_orders(err))
        .or_else(|| failures.iter().find(|err| err.code() != HELD))
        .or_else(|| failures.first())
    {
        let detail = failures
            .iter()
            .map(JobError::message)
            .collect::<Vec<_>>()
            .join("; ");
        // Every node's outcome stays in the result, so a caller never reads one code for all.
        return Err(first.clone().map_message(|_| detail).with_details(json!({
            "nodes": nodes,
            "duration_ms": started.elapsed().as_millis() as u64,
        })));
    }
    Ok(json!({
        "nodes": nodes,
        "duration_ms": started.elapsed().as_millis() as u64,
    }))
}

/// The code of a node that waited for a first agent change that failed.
const HELD: &str = "node.converge_held";

/// What kept a node's agent swap from starting, when that busy swap was the node's only failure
/// (`tools::converge_tools` reports it so).
fn busy_reason(error: &JobError) -> Option<&str> {
    if error.code() != tools::AGENT_UPDATE_BUSY {
        return None;
    }
    error.details()?.get("busy_reason")?.as_str()
}

fn deferred_for_orders(error: &JobError) -> bool {
    busy_reason(error) == Some(orbit_proto::BusyReason::ActiveOrders.as_str())
}

/// A failed node's entry in `result.nodes`: its code, a busy swap's reason, the Tools' answer, and
/// for a held node the outcome of the node that held it.
fn failed_outcome(error: &JobError) -> Value {
    let details = error.details();
    if error.code() == HELD {
        return json!({
            "status": "held",
            "error_code": HELD,
            "held_by": details.and_then(|d| d.get("held_by")),
        });
    }
    let mut out = json!({"status": "failed", "error_code": error.code()});
    if let Some(reason) = busy_reason(error) {
        out["busy_reason"] = json!(reason);
    }
    if let Some(tools) = details.and_then(|d| d.get("tools")) {
        out["tools"] = structured(tools);
    }
    out
}

/// Each Tool's and apt repository's structured outcome from a `tool.converge` answer, without the
/// agent's free text.
fn structured(answer: &Value) -> Value {
    let pick = |items: &Value, keys: &[&str]| -> Vec<Value> {
        items
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                keys.iter()
                    .filter_map(|key| item.get(*key).map(|v| ((*key).to_owned(), v.clone())))
                    .collect::<Map<_, _>>()
                    .into()
            })
            .collect()
    };
    json!({
        "tools": pick(&answer["tools"], &["id", "status", "outcome", "error_code", "busy_reason"]),
        "repositories": pick(&answer["repositories"], &["name", "status", "error_code"]),
    })
}

/// The ids of a node's orders.
#[derive(Clone)]
struct Orders {
    roles: String,
    /// A Mac's device settings.
    devices: String,
    /// The node's Remote Control Terminal.
    terminal: String,
    tools: String,
    registry: String,
    mailpit: String,
    node_mailpit: String,
}

/// A node's work, decided before anything is sent.
struct Prepared {
    started: Instant,
    work: Plan,
    observed_at: Option<DateTime<Utc>>,
    agent_already_current: bool,
}

/// A node's plan as the Operation's `plan` step records it.
#[derive(Serialize, Deserialize)]
struct Stored {
    work: Plan,
    observed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    agent_already_current: bool,
}

/// The step that keeps the converge's plan: each node's work, before anything is sent.
const STEP_PLAN: &str = "plan";

/// Each target's work: the plan the Operation recorded ([`STEP_PLAN`]), or a new one, recorded before anything is sent.
/// A node without a recorded plan failed to plan and got nothing, so it plans again.
async fn plans(
    state: &AppState,
    targets: &[Target],
    full: bool,
    agent_fleet: bool,
) -> Result<Vec<Result<Prepared, JobError>>, JobError> {
    if let Some(stored) = load_step(STEP_PLAN).await? {
        let mut out = Vec::new();
        for target in targets {
            out.push(
                match serde_json::from_value::<Stored>(stored["nodes"][&target.node].clone()) {
                    Ok(s) => Ok(Prepared {
                        started: Instant::now(),
                        work: s.work,
                        observed_at: s.observed_at,
                        agent_already_current: s.agent_already_current,
                    }),
                    Err(_) => prepare(state, target, full, agent_fleet).await,
                },
            );
        }
        return Ok(out);
    }
    let prepared = join_all(targets.iter().map(|t| prepare(state, t, full, agent_fleet))).await;
    let nodes: Map<String, Value> = targets
        .iter()
        .zip(&prepared)
        .filter_map(|(t, p)| {
            let p = p.as_ref().ok()?;
            let stored = Stored {
                work: p.work.clone(),
                observed_at: p.observed_at,
                agent_already_current: p.agent_already_current,
            };
            Some((t.node.clone(), serde_json::to_value(stored).ok()?))
        })
        .collect();
    record_step(STEP_PLAN, &json!({"nodes": nodes})).await?;
    Ok(prepared)
}

/// Refuses activating or converging any singleton role on `node` while another node holds it
/// (`db::other_role_holder`), using Orbit's `node.role_conflict` error code.
async fn check_singleton_roles(node: &str, roles: &[(String, String)]) -> Result<(), JobError> {
    for (role, _) in roles {
        if is_singleton_role(role)
            && let Some(holder) = db::other_role_holder(role, node).await.map_err(db_err)?
        {
            return Err(JobError::coded(
                "node.role_conflict",
                format_args!(
                    "Role [{}] is already assigned to node [{holder}].",
                    ownership_name(role)
                ),
            ));
        }
    }
    Ok(())
}

async fn prepare(
    state: &AppState,
    target: &Target,
    full: bool,
    agent_fleet: bool,
) -> Result<Prepared, crate::operations::JobError> {
    let started = Instant::now();
    let Some(node) = db::get_node(&target.node).await.map_err(db_err)? else {
        return Err("node was removed".into());
    };
    if node.platform == "macos" {
        // The device Tools are claimed when they are sent ([`tools::claim_device_tools`]).
        return Ok(Prepared {
            started,
            work: Plan {
                macos_settings: Some(Box::new(node.settings)),
                ..Plan::default()
            },
            observed_at: state
                .node_states
                .latest(&target.node)
                .map(|s| s.observed_at),
            agent_already_current: false,
        });
    }
    check_singleton_roles(&target.node, &target.roles).await?;
    let tools = if target.tools {
        db::tools::list(&target.node).await.map_err(db_err)?
    } else {
        Vec::new()
    };
    let observed = state
        .presence
        .is_online(&target.node)
        .then(|| state.node_states.latest(&target.node))
        .flatten();
    let standalone = !agent_fleet
        && observed
            .as_ref()
            .and_then(|s| s.conn_server_observation.as_ref())
            .is_some_and(|o| o.host.is_some());
    let conn_server = if target.roles.iter().any(|(role, _)| role == "app-dev") || standalone {
        crate::hub_release::conn_server::conn_server_target(&node).await?
    } else {
        None
    };
    let desired = Desired {
        roles: target.roles.iter().map(|(r, _)| r.clone()).collect(),
        tools: desired_tools(&tools),
        role_settings: node.settings.digest(),
        transport_ports: Some(state.firewall_ports.transport()),
        firewall: node.firewall.wanted,
        firewall_stale: node.firewall.stale
            || !orbit_hub_core::firewall::snapshot::current(state, &node).await?,
        firewall_conflict: node.firewall.conflict,
        pki: node_pki(&node, &state.domain_suffix)
            .await?
            .map(|p| p.digest()),
        runtimes: orbit_hub_core::converge::runtimes_digest(&node)
            .await
            .map_err(db_err)?,
        mail: development_mail::target().await.map_err(db_err)?,
        conn_server: conn_server.as_ref().map(|pin| pin.digest()),
        host_conn_server: conn_server.filter(|_| standalone).map(|pin| pin.sha256),
        provider_clis: db::provider_approval::of(&target.node)
            .await
            .map_err(db_err)?,
        fleet_root_ca: db::pki::root_certificate().await.map_err(db_err)?,
        hub_key: Some(db::hub_key::public_key().await.map_err(db_err)?),
        hub_url: state.hub_url.as_deref().map(str::to_owned),
        agent_roles: state.node_states.known_roles(&target.node),
    };
    let agent = state.presence.online_agent(&target.node);
    Ok(Prepared {
        started,
        work: plan(&desired, observed.as_ref(), agent.as_ref(), full),
        observed_at: observed.as_ref().map(|s| s.observed_at),
        agent_already_current: full && agent_in_sync(&desired, agent.as_ref()),
    })
}

fn record_converge_receipt(state: &AppState, node: &str, res: &Value) {
    if let Ok(fresh) = serde_json::from_value::<NodeState>(res["state"].clone())
        && fresh.node == node
    {
        state.node_states.record_receipt(fresh, Utc::now());
    }
}

/// Waits for the turn to send `node` its Terminal order. Each sender reads the records in its turn, so a node never gets an
/// older allowlist after a newer one.
pub(crate) async fn terminal_turn(state: &AppState, node: &str) -> Result<Claim, JobError> {
    super::cancel::wait(async {
        let key = Key::new(ResourceKind::TerminalSend, node);
        let turn = state.locks.claim([key], None).await;
        Ok(turn.expect("an untimed Terminal claim waits until free"))
    })
    .await
}

/// Sends `node` its Remote Control Terminal order ([`crate::converge::terminal_order`]) as order `order` when it can apply
/// it and has not. With `again` a Terminal that is on gets it whatever the node reports, which is how a caller has a node
/// retry one that is not installed or failed. Answers the status the node reported back, or None without an order.
pub(crate) async fn converge_terminal(
    state: &AppState,
    node: &str,
    again: bool,
    order: String,
    _turn: Claim,
) -> Result<Option<Value>, JobError> {
    let Some(record) = db::get_node(node).await.map_err(db_err)? else {
        return Ok(None);
    };
    let known = state.node_states.known_roles(node);
    // One that is away gets its order when it returns.
    if !record.agent
        || !state.presence.is_online(node)
        || !known.supports(orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY)
    {
        return Ok(None);
    }
    let wanted = crate::converge::terminal_order(&record)
        .await
        .map_err(db_err)?;
    let report = state.node_states.latest(node);
    if !(again && wanted.enabled)
        && !crate::converge::terminal_pending(&wanted, report.as_ref(), &known)
    {
        return Ok(None);
    }
    let kind = action::REMOTE_CONTROL_TERMINAL_CONVERGE;
    let res = send_order(state, node, kind, json!(wanted), order).await?;
    record_converge_receipt(state, node, &res);
    Ok(Some(res["state"]["remote_control_terminal"].clone()))
}

/// A node's outcome with that of its Terminal order.
fn with_terminal(applied: JobResult, terminal: Result<Option<Value>, JobError>) -> JobResult {
    let mut out = applied?;
    if let Some(status) = terminal? {
        out["status"] = json!("converged");
        out["remote_control_terminal"] = status;
    }
    Ok(out)
}

async fn apply(
    state: &AppState,
    target: &Target,
    p: Prepared,
    full: bool,
    operator: bool,
    orders: Orders,
) -> Result<Value, crate::operations::JobError> {
    let Prepared {
        started,
        work,
        observed_at,
        ..
    } = p;
    let vpn_mode = if full {
        crate::vpn::PeerConverge::Full
    } else {
        crate::vpn::PeerConverge::IfChanged
    };
    check_singleton_roles(&target.node, &target.roles).await?;
    let mut out = json!({
        "status": "unchanged",
        "unchanged": work.unchanged,
        "observed_at": observed_at,
    });
    if let Some(settings) = work.macos_settings {
        match online(state, &target.node).await? {
            None => return Err("node was removed".into()),
            Some(false) => return Err("node is offline".into()),
            Some(true) => {}
        }
        let Some(mut node) = db::get_node(&target.node).await.map_err(db_err)? else {
            return Err("node was removed".into());
        };
        // A switch that moved since this plan converges again afterwards. This order carries what was planned.
        node.settings = *settings;
        // Neither service waits for the other or fails with it: both run before either's failure ends the Operation.
        let host = converge_mac_host(state, &node, full, orders.roles).await;
        // A converge scoped to roles touches no Tool.
        let tools = target.tools.then_some(orders.tools);
        let devices = converge_devices(state, &node, full, orders.devices, tools).await;
        let host = host?;
        let (applied, tools) = devices?;
        if let Some(tools) = &tools {
            out["tools"] = tools.clone();
        }
        if host || applied || tools.is_some() {
            out["status"] = json!("converged");
        }
        out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
        return Ok(out);
    }
    let websocket = match target
        .roles
        .iter()
        .find(|(role, _)| role == "websocket")
        .map(|(_, status)| status.as_str())
    {
        None => false,
        Some(before) => {
            before != "active"
                || crate::db::websockets::node_record(&target.node)
                    .await
                    .map_err(db_err)?
                    .is_none()
        }
    };
    let ws_activation = if websocket {
        WebsocketActivation::AfterListener
    } else {
        WebsocketActivation::Immediate
    };
    if state.presence.is_online(&target.node) {
        Box::pin(super::clusters::clear_before_converge(state, &target.node)).await?;
    }
    let rebind = Rebind::of(state, target).await?;
    let holder = target
        .roles
        .iter()
        .any(|(role, _)| role == development_mail::ROLE);
    let mailpit = if holder {
        let node = db::get_node(&target.node)
            .await
            .map_err(db_err)?
            .ok_or("node was removed")?;
        let desired = mailpit::Desired::new(state, &node)?;
        if work.roles.iter().any(|role| role == development_mail::ROLE)
            || desired.needs_converge(state).await?
        {
            Some(desired)
        } else {
            None
        }
    } else {
        None
    };
    let app_dev = target.roles.iter().any(|(role, _)| role == "app-dev");
    // Only a node that switched to the fleet's Mailpit gives up its own Route.
    let retired = app_dev && retires_node_mailpit(state, &target.node).await?;
    record_roles(target, &work.unchanged, None, ws_activation).await?;
    settle_tools(&target.node, &work.met_tools).await?;
    if work.is_empty() && !websocket && rebind.is_empty() && mailpit.is_none() && !retired {
        if state.presence.is_online(&target.node) {
            refresh_router(state, &target.node).await;
            out["vpn"] = crate::vpn::converge_node(state, &target.node, vpn_mode).await?;
        }
        out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
        return Ok(out);
    }
    match online(state, &target.node).await? {
        None => return Err("node was removed".into()),
        Some(false) => return Err("node is offline".into()),
        Some(true) => {}
    }
    let mut rebind = rebind;
    out["status"] = json!("converged");
    let log_phase = |phase: &str, start: Instant, result: &JobResult| {
        let error = result.as_ref().err();
        let receipt = result.as_ref().ok();
        tracing::info!(
            operation = super::current_operation().map(tracing::field::display),
            node = %target.node,
            phase,
            duration_ms = start.elapsed().as_millis() as u64,
            error_code = error.map(JobError::code),
            busy_reason = error.and_then(busy_reason),
            host_conn_server_error = receipt.and_then(host_conn_server_error),
            host_conn_server_problem = receipt.and_then(host_conn_server_problem),
            "node.converge phase"
        );
    };
    if work.firewall && operator {
        orbit_hub_core::firewall::snapshot::overrule(state, &target.node).await?;
    }
    if work.has_node_work() {
        let mut params = role_params(
            target,
            &work.roles,
            full,
            &state.domain_suffix,
            work.fleet_root_ca.as_deref(),
            &state.github_api,
        )
        .await?;
        if operator {
            params[orbit_proto::firewall::confirm::RETRY_PARAM] = json!(true);
        }
        if work.host_conn_server {
            if !work.roles.iter().any(|role| role == "app-dev") {
                let node = db::get_node(&target.node)
                    .await
                    .map_err(db_err)?
                    .ok_or("node was removed")?;
                attach_conn_server(&mut params, &node, &state.github_api).await?;
            }
            if params.get("conn_server").is_none() {
                return Err(JobError::coded(
                    "conn.conn_server_release_missing",
                    "no verified host Conn Server pin at dispatch",
                ));
            }
            params["host_conn_server"] = json!(true);
        }
        if work.provider_cli {
            params["provider_cli"] = json!(true);
        }
        // Only here, where the node's own Mailpit Route and ports go right after the switch: never in the runtime
        // converge an Instance triggers.
        if work.roles.iter().any(|role| role == "app-dev")
            && let Some(mail) = development_mail::target().await.map_err(db_err)?
        {
            params["mail_target"] = json!(mail);
        }
        if work.provider_cli || work.host_conn_server {
            attach_provider_clis(&mut params, &target.node).await?;
        }
        attach_dns_pin(&mut params, &work.roles, &target.node, state).await;
        if let Some(broker) = broker_params(state, &target.node, &work.roles).await? {
            params["nats"] = broker;
        }
        if let Some(bus) = bus_params(state, &target.node, &work.roles).await? {
            params["bus"] = bus;
        }
        let start = Instant::now();
        let res = send_order(
            state,
            &target.node,
            action::NODE_CONVERGE,
            params,
            orders.roles,
        )
        .await;
        log_phase(action::NODE_CONVERGE, start, &res);
        let res = res?;
        record_converge_receipt(state, &target.node, &res);
        record_node_outcome(target, &res, &mut out, ws_activation).await?;
        // The roles may have made or removed the bridge: compare with the state the agent answered.
        rebind = Rebind::of(state, target).await?;
    }
    if websocket || rebind.websocket {
        out["registry"] = crate::api::websockets::apply_on_order(
            state.clone(),
            target.node.clone(),
            orders.registry,
        )
        .await
        .map_err(|e| format!("websocket listener: {e}"))?;
        record_websocket_active(target, &work.unchanged, out.get("roles")).await?;
    }
    if !rebind.servers.is_empty() {
        let mut rebound = Vec::new();
        for server in &rebind.servers {
            rebound.push(crate::api::databases::rebind_server(state, server).await?);
        }
        out["database_servers"] = json!(rebound);
    }
    if let Some(mailpit) = mailpit {
        mailpit.publish(state, &orders.mailpit).await?;
    }
    if app_dev && retires_node_mailpit(state, &target.node).await? {
        mailpit::retire_node_route(state, &target.node, &orders.node_mailpit).await?;
        drop_retired_settings(&target.node).await?;
    }
    if !work.tools.is_empty() {
        let ids: Vec<i64> = work.tools.iter().map(|t| t.id).collect();
        let tools = tools::tools_by_id(&target.node, &ids).await?;
        let start = Instant::now();
        let result = tools::converge_tools(state, &target.node, &tools, orders.tools).await;
        log_phase(action::TOOL_CONVERGE, start, &result);
        out["tools"] = result?;
    }
    refresh_router(state, &target.node).await;
    out["vpn"] = crate::vpn::converge_node(state, &target.node, vpn_mode).await?;
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Ok(out)
}

/// Sends `node` what a Router has to know of the Routes that it forwards, as a change of one of them does. After a release its agent can
/// keep more of that than the one before did, and is the new one by now. A failure is on record for the next converge or Route change,
/// and holds up nothing here.
async fn refresh_router(state: &AppState, node: &str) {
    let refreshed = async {
        let cluster = db::clusters::for_member(node).await.map_err(db_err)?;
        if cluster
            .as_ref()
            .and_then(db::clusters::Cluster::active_router)
            != Some(node)
        {
            return Ok(());
        }
        RouteChanges::lock(state, [node]).await?.refresh().await
    };
    if let Err(error) = Box::pin(refreshed).await {
        let error: JobError = error;
        tracing::warn!(%node, %error, "the Cluster Router keeps its configuration for now");
    }
}

/// The identity a Mac serves viewers under, for `service`.
fn mac_identity(
    state: &AppState,
    node: &db::Node,
    service: &str,
) -> Result<orbit_proto::host_link::Identity, JobError> {
    state
        .nats_keys
        .mac_identity(node)
        .ok_or_else(|| format!("{service} needs a registered WireGuard IPv4 address").into())
}

/// Sends the Mac `node` what it lacks of the Hub's public key and HTTP origin, its Screen setting and the approved provider
/// CLIs, in one order. Every order carries the key, and the origin to an agent that takes it
/// ([`crate::bulk::configure_order`]), so a Mac that lacks nothing else gets one without settings; an agent that cannot keep
/// them gets none for them. An order with the setting sets Screen up again and ends its viewer, so the setting goes only to a Mac where it was ever set and
/// that has not applied it. An order without it leaves Screen as it is.
async fn converge_mac_host(
    state: &AppState,
    node: &db::Node,
    full: bool,
    order: String,
) -> Result<bool, JobError> {
    let settings = &node.settings;
    let report = state.node_states.latest(&node.name);
    // A Mac that hosts Conn or runs CLIs reports them, and holds the approved set it reports.
    let approved = db::provider_approval::of(&node.name)
        .await
        .map_err(db_err)?;
    let clis = report
        .as_ref()
        .filter(|s| s.provider_clis.is_some() && approved.is_some());
    let clis_outdated = clis.is_some_and(|s| {
        Desired {
            provider_clis: approved.clone(),
            ..Desired::default()
        }
        .provider_clis_outdated(s)
    });
    let screen_due = settings.remote_control.is_some()
        && (full || crate::converge::mac_screen_pending(node, report.as_ref()));
    let hub_due = crate::converge::HubFacts {
        key: &db::hub_key::public_key().await.map_err(db_err)?,
        url: state.hub_url.as_deref(),
    }
    .pending(
        state.presence.online_agent(&node.name).as_ref(),
        &state.node_states.known_roles(&node.name),
    );
    if !screen_due && !clis_outdated && !hub_due {
        return Ok(false);
    }
    let mut params = json!({"roles": [], "full": full});
    if screen_due {
        params["settings"] = json!(settings);
        if settings.remote_control == Some(true) {
            params["host_identity"] = json!(mac_identity(state, node, "Remote Control")?);
        }
    }
    if clis.is_some() {
        params["provider_clis"] = json!(approved);
    }
    let res = send_order(state, &node.name, action::NODE_CONVERGE, params, order).await?;
    record_converge_receipt(state, &node.name, &res);
    Ok(true)
}

/// Sends the Mac `node` its device settings when it can apply them and has not, then the Tools its devices need as order
/// `tools_order`, or none without one. Answers whether it sent the settings, and the Tools' outcome when it sent any.
async fn converge_devices(
    state: &AppState,
    node: &db::Node,
    full: bool,
    order: String,
    tools_order: Option<String>,
) -> Result<(bool, Option<Value>), JobError> {
    let known = state.node_states.known_roles(&node.name);
    let report = state.node_states.latest(&node.name);
    let report = report.as_ref().filter(|_| !full);
    if node.settings.offers_devices() {
        mac_identity(state, node, "Simulators")?;
    }
    let wanted = state.nats_keys.devices_order(node);
    let pending = crate::converge::mac_devices_pending(wanted.as_ref(), report, &known);
    if pending {
        let params = json!(wanted);
        let res = send_order(state, &node.name, action::DEVICES_CONVERGE, params, order).await?;
        record_converge_receipt(state, &node.name, &res);
    }
    let Some(tools_order) = tools_order else {
        return Ok((pending, None));
    };
    // After the settings: a failed install never keeps a switch from reaching the Mac. The receipt may have taken long, so
    // the Tools follow the switch as it is now.
    let reported = state.node_states.reported(&node.name);
    let tools = tools::claim_device_tools(&node.name, reported.as_ref(), full).await?;
    if tools.waiting {
        // It waits until this Operation and the other caller's ended, then restores the pins.
        crate::api::converge::reconcile_mac(state.clone(), node.name.clone());
    }
    let sent = if tools.send.is_empty() {
        None
    } else {
        Some(tools::converge_device_tools(state, &node.name, &tools.send, tools_order).await?)
    };
    Ok((pending, sent))
}

/// Whether the node's development mail goes to the fleet's Mailpit while something of its own Mailpit is still recorded:
/// its Route or its port settings.
async fn retires_node_mailpit(state: &AppState, node: &str) -> Result<bool, JobError> {
    let Some(mail) = development_mail::target().await.map_err(db_err)? else {
        return Ok(false);
    };
    if !development_mail::switched(state.node_states.latest(node).as_ref(), mail) {
        return Ok(false);
    }
    let settings = db::get_node(node)
        .await
        .map_err(db_err)?
        .is_some_and(|n| n.settings != n.settings.without_retired());
    Ok(settings || mailpit::has_node_route(node).await?)
}

/// Stores the node's settings without the ports of the Mailpit it no longer runs.
async fn drop_retired_settings(node: &str) -> Result<(), JobError> {
    db::transaction(async |_| {
        if let Some(record) = db::get_node(node).await? {
            db::node_settings::set_settings(node, &record.settings.without_retired()).await?;
        }
        Ok(())
    })
    .await
    .map_err(db_err)?;
    Ok(())
}

fn host_conn_server_error(receipt: &Value) -> Option<&str> {
    receipt["host_conn_server_error"].as_str()
}

fn host_conn_server_problem(receipt: &Value) -> Option<&str> {
    receipt["host_conn_server_problem"].as_str()
}

/// Provider maintenance retries from the agent's next observation. Report it
/// alongside the roles without holding the remaining work or the fleet rollout.
async fn record_node_outcome(
    target: &Target,
    receipt: &Value,
    out: &mut Value,
    ws_activation: WebsocketActivation,
) -> Result<(), JobError> {
    let roles = &receipt["roles"];
    if let Some((role, error)) = record_roles(target, &[], Some(roles), ws_activation).await? {
        return Err(error.map_message(|text| format!("role {}: {text}", ownership_name(&role))));
    }
    out["roles"] = roles.clone();
    if !receipt["mail"].is_null() {
        out["mail"] = receipt["mail"].clone();
    }
    // What the node holds and runs after this order, failures included: readable per machine.
    if let Some(report) = receipt["state"].get("provider_clis") {
        let mut report = report.clone();
        // The digest names the set; its downloads are no outcome.
        if let Some(report) = report.as_object_mut() {
            report.remove("held");
        }
        out["provider_clis"] = report;
    }
    let problems: Vec<_> = [
        receipt["provider_cli_problem"].as_str(),
        host_conn_server_problem(receipt),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !problems.is_empty() {
        out["problems"] = json!(problems);
    }
    if let Some(code) = host_conn_server_error(receipt) {
        return Err(JobError::coded(code, "host Conn Server upgrade failed"));
    }
    Ok(())
}

/// Projects matching observations onto owned Tool records, including after a Hub restart.
async fn settle_tools(node: &str, met: &[MetTool]) -> Result<(), JobError> {
    if met.is_empty() {
        return Ok(());
    }
    let current = db::tools::list(node).await.map_err(db_err)?;
    for item in met {
        let Some(tool) = current
            .iter()
            .find(|tool| tool.id == item.id && tool.owned && !tool.is_core())
        else {
            continue;
        };
        if !desired_tool(tool).is_some_and(|desired| desired.accepts_version(&item.version)) {
            continue;
        }
        if tool.status != "installed"
            || tool.installed_version.as_deref() != Some(item.version.as_str())
            || tool.failed_operation.is_some()
        {
            db::tools::set_installed(tool.id, Some(&item.version), None, Utc::now())
                .await
                .map_err(db_err)?;
        }
    }
    Ok(())
}

/// The agent's `node.converge` params for `roles`, the roles of `target` that converge now. Carries the node's database
/// servers when any converge role binds them, and, when `app-dev` converges, each active development Instance's
/// recorded address: the agent pins a running container's unpinned NIC to it, and refuses to pin one that holds
/// another, since Caddy routes to the recorded address.
pub(crate) async fn role_params(
    target: &Target,
    roles: &[String],
    full: bool,
    domain: &str,
    fleet_root_ca: Option<&str>,
    github_api: &str,
) -> Result<Value, String> {
    let Some(node) = db::get_node(&target.node).await.map_err(db_err)? else {
        return Err("node was removed".into());
    };
    let mut params = json!({"roles": roles, "full": full, "settings": node.settings});
    // A node with an app role installs the approved provider CLIs with its runtime; no other node runs them.
    if node.agent
        && node.roles.iter().any(|r| {
            r.status != "removing" && orbit_hub_core::converge::APP_ROLES.contains(&r.role.as_str())
        })
    {
        attach_provider_clis(&mut params, &target.node).await?;
    }
    if let Some(pem) = fleet_root_ca {
        params["fleet_root_ca"] = json!(pem);
    }
    if let Some(pki) = node_pki(&node, domain).await? {
        params["pki"] = json!(pki);
    }
    if let Some(runtimes) = orbit_hub_core::converge::runtimes(&node)
        .await
        .map_err(db_err)?
    {
        params["runtimes"] = json!(runtimes);
    }
    let db_servers = db::databases::list_servers_on_node(&target.node)
        .await
        .map_err(db_err)?;
    let has_database_role = target.roles.iter().any(|(r, _)| r == "database");
    if !db_servers.is_empty()
        || (has_database_role
            && roles
                .iter()
                .any(|r| matches!(r.as_str(), "database" | "app-dev" | "app-prod")))
    {
        params["database_servers"] = json!(
            db_servers
                .iter()
                .map(|s| json!({"slug": s.slug, "driver": s.driver, "port": s.port, "status": s.status}))
                .collect::<Vec<_>>()
        );
    }
    if roles.iter().any(|r| r == "app-dev") {
        params["instances"] = json!(
            db::instances::development_addresses(&target.node)
                .await
                .map_err(db_err)?
                .into_iter()
                .map(|(id, address)| json!({"id": id, "address": address}))
                .collect::<Vec<_>>()
        );
        // Mint the ephemeral 35-minute presigned S3 GET URL ONLY at dispatch time inside the
        // sealed `node.converge` payload (never persisted to `operations`, `operation_steps`, or logs).
        // Without an active release at or above the reader-capable floor
        // (`conn_server::CONN_SERVER_FLOOR_COMMIT`, by commit ancestry) the payload carries no `conn_server`:
        // the agent keeps running existing Instances on their installed Conn Server and refuses to
        // create new ones.
        if node.agent && node.platform == "linux" {
            attach_conn_server(&mut params, &node, github_api).await?;
        }
    }
    Ok(params)
}

/// The provider CLIs the Hub approves for `node` now. Before the fleet's baseline is known the order names none, and the
/// machine keeps the ones it has.
async fn attach_provider_clis(params: &mut Value, node: &str) -> Result<(), String> {
    if let Some(set) = db::provider_approval::of(node).await.map_err(db_err)? {
        params["provider_clis"] = json!(set);
    }
    Ok(())
}

async fn attach_conn_server(
    params: &mut Value,
    node: &db::Node,
    github_api: &str,
) -> Result<(), String> {
    match crate::hub_release::conn_server::mint_active_conn_server_pin_for_node(node, github_api)
        .await
    {
        Ok(pin) => params["conn_server"] = json!(pin),
        Err(err) if err.is_unavailable() => {
            tracing::warn!(
                node = %node.name,
                code = err.code(),
                "node converge carries no Linux Conn Server pin: {err}"
            );
        }
        Err(err) => return Err(err.to_string()),
    }
    Ok(())
}

/// The `dns` role owner moves port 53 to `orbit-dns.service` once it holds a verified build, so a converge that sends
/// `dns` carries the `orbit-dns` pin. Without one the payload carries no `dns` and the node keeps the private DNS it
/// serves: a missing pin never fails converge.
async fn attach_dns_pin(params: &mut Value, roles: &[String], node: &str, state: &AppState) {
    if !roles.iter().any(|r| r == "dns") {
        return;
    }
    if let Some(pin) = server_pin(state, Server::Dns, node).await {
        params["dns"] = json!(pin);
    }
}

/// The build of `server` for the managed Linux `node`, signed for it alone; `None` without a verified one
/// ([`orbit_hub_core::state::Hooks::server_pin`]). Only an order that installs or converges the server's role carries it:
/// `dns.converge` zone updates never mint a download grant.
pub(crate) async fn server_pin(state: &AppState, server: Server, node: &str) -> Option<BinaryPin> {
    match db::get_node(node).await {
        Ok(Some(n)) if n.agent && n.platform == "linux" => {}
        _ => return None,
    }
    match crate::hub_release::agent_assets::server_pin(&state.github_api, server, node).await {
        Ok(pin) => pin,
        Err(err) => {
            let binary = server.binary();
            tracing::warn!(%node, binary, "the order carries no build of the server: {err}");
            None
        }
    }
}

/// The message bus's part ([`orbit_hub_core::bus_role::params`]) of a converge of `roles` on `node` that includes `bus`. The
/// server's key is in it, so it goes only into the sealed `node.converge` params and is never logged or recorded.
async fn bus_params(
    state: &AppState,
    node: &str,
    roles: &[String],
) -> Result<Option<Value>, String> {
    if !roles.iter().any(|r| r == orbit_proto::BUS_ROLE) {
        return Ok(None);
    }
    let Some(record) = db::get_node(node).await.map_err(db_err)? else {
        return Err("node was removed".into());
    };
    orbit_hub_core::bus_role::params(state, &record)
        .await
        .map(Some)
}

/// The broker config ([`orbit_proto::nats::BrokerConfig`]) for a converge of `roles` on `node` that includes `nats`,
/// prepared on the Hub ([`orbit_hub_core::nats_config::broker_config`]). It goes only into the sealed `node.converge` params:
/// the WebSocket leaf's key is in it, so it is never logged or recorded.
pub(crate) async fn broker_params(
    state: &AppState,
    node: &str,
    roles: &[String],
) -> Result<Option<Value>, String> {
    if !roles.iter().any(|r| r == "nats") {
        return Ok(None);
    }
    let Some(record) = db::get_node(node).await.map_err(db_err)? else {
        return Err("node was removed".into());
    };
    Ok(orbit_hub_core::nats_config::broker_config(state, &record)
        .await?
        .map(|broker| json!(broker)))
}

/// The PKI `node` holds when one of its roles serves sites ([`crate::pki::for_roles`]): the root and the node's
/// intermediate, issued or reissued here when due.
async fn node_pki(
    node: &db::Node,
    domain: &str,
) -> Result<Option<orbit_proto::pki::NodePki>, String> {
    crate::pki::for_roles(
        &node.name,
        node.roles
            .iter()
            .filter(|r| r.status != "removing")
            .map(|r| r.role.as_str()),
        domain,
    )
    .await
}

/// What still binds another Instance bridge address than the node reports now (its fresh state's `bridge_address`):
/// the bridge came or went after Reverb's listener or a database server started.
#[derive(Default)]
struct Rebind {
    /// Reverb's listener: the node's `websocket` record holds another bridge address.
    websocket: bool,
    /// Active database servers that record a different bridge or LAN address.
    servers: Vec<db::databases::Server>,
}

impl Rebind {
    /// What needs a rebind. A node with no state in the node state bucket binds its listener and every active database
    /// server again, as a node without a state gets every item: a rebind is never dropped unseen.
    async fn of(state: &AppState, target: &Target) -> Result<Self, String> {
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
        let Some(observed) = state
            .presence
            .is_online(&target.node)
            .then(|| state.node_states.latest(&target.node))
            .flatten()
        else {
            return Ok(Self {
                websocket: listener.is_some(),
                servers,
            });
        };
        let bridge = observed.bridge_address.as_deref();
        let node = db::get_node(&target.node).await.map_err(db_err)?;
        let lan = observed
            .firewall
            .as_ref()
            .filter(|firewall| firewall.mode == PolicyMode::Enforce)
            .and_then(|_| node.as_ref()?.lan_ip.as_deref())
            .and_then(crate::lan::private_host)
            .map(|ip| ip.to_string());
        Ok(Self {
            websocket: listener.is_some_and(|r| r.bridge_address.as_deref() != bridge),
            servers: servers
                .into_iter()
                .filter(|s| s.bridge_address.as_deref() != bridge || s.lan_address != lan)
                .collect(),
        })
    }

    fn is_empty(&self) -> bool {
        !self.websocket && self.servers.is_empty()
    }
}

/// The job of a running `node.converge`, rebuilt after a Hub restart: its nodes and roles from the records, its plans
/// from the Operation's `plan` step ([`plans`]). It holds the nodes again until it ends; none when one is held.
pub fn resume(state: &AppState, op: &Operation) -> Option<Resumed> {
    if op.kind != kind::NODE_CONVERGE {
        return None;
    }
    if op.input.get("provider_template").is_some() {
        return Some(Resumed::claiming(
            Box::pin(super::provider_template::recover(state.clone(), op.clone())) as Job,
        ));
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
    let origin = Origin::of(&op.input);
    let deferred_pin: Option<DeferredAgentPin> = op
        .input
        .get("deferred_agent_pin")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let state = state.clone();
    let job: Job = Box::pin(async move {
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
        run_with_pin(state, targets, full, deferred_pin, origin).await
    });
    Some(Resumed::from(job))
}

/// Applies a deferred fleet agent rollout pin once exclusive Hub FIFO ownership of every target
/// node is held. Only outdated Linux agent Tools on target nodes matching a carried architecture
/// pin are updated.
async fn apply_deferred_agent_pin(
    targets: &[Target],
    pin: &DeferredAgentPin,
) -> Result<(), JobError> {
    db::transaction(async |_| {
        let now = Utc::now();
        for target in targets {
            let Some(node) = db::get_node(&target.node).await? else {
                continue;
            };
            let Some(platform) =
                orbit_hub_core::release_assets::Platform::for_node(&node).filter(|p| p.is_linux())
            else {
                continue;
            };
            let Some(release) = pin.release_for(platform) else {
                continue;
            };
            let Some(tool) = db::tools::find(
                &target.node,
                db::tools::ORBIT_MANAGER,
                db::tools::AGENT_PACKAGE,
            )
            .await?
            else {
                continue;
            };
            let platform_mismatch = tool.release.as_ref().is_some_and(|stored| {
                orbit_hub_core::release_assets::own_pin_target(&stored.url)
                    .is_some_and(|(_, stored_platform)| stored_platform != platform)
                    || stored
                        .manifest
                        .as_deref()
                        .is_some_and(|manifest| manifest.platform != platform.as_str())
            });
            if tool.desired_version.as_deref() != Some(pin.sha.as_str())
                || tool.release.is_none()
                || platform_mismatch
            {
                db::tools::set_intent(
                    tool.id,
                    Some(&pin.sha),
                    tool.apt_repository_id,
                    Some(release),
                    &tool.status,
                    now,
                )
                .await?;
            }
        }
        Ok(())
    })
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Whether `record_roles` activates `websocket` right away or leaves its activation until
/// `websocket.listener` succeeds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WebsocketActivation {
    Immediate,
    AfterListener,
}

/// Persists a role status change, guarding singleton activations against concurrent holders.
async fn set_role_status(
    node: &str,
    role: &str,
    before: &str,
    status: &str,
) -> Result<(), JobError> {
    if status == before {
        return Ok(());
    }
    let now = Utc::now();
    if status == "active" && is_singleton_role(role) {
        let conflict: Option<String> = crate::db::transaction(async |_| {
            if let Some(holder) = db::other_role_holder(role, node).await? {
                return Ok(Some(holder));
            }
            db::set_role(node, role, status, now).await?;
            Ok(None)
        })
        .await
        .map_err(db_err)?;
        if let Some(holder) = conflict {
            return Err(JobError::coded(
                "node.role_conflict",
                format_args!(
                    "Role [{}] is already assigned to node [{holder}].",
                    ownership_name(role)
                ),
            ));
        }
    } else {
        db::set_role(node, role, status, now)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// Promotes `websocket` to `active` after `apply_on_order` configures the listener, using the same
/// singleton check as [`record_roles`].
async fn record_websocket_active(
    target: &Target,
    unchanged: &[String],
    outcomes: Option<&Value>,
) -> Result<(), crate::operations::JobError> {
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
/// keeps its status. Under [`WebsocketActivation::AfterListener`], promoting `websocket` to
/// `active` is deferred until `websocket.listener` succeeds (failures are still recorded).
/// Returns the failed role and its error.
async fn record_roles(
    target: &Target,
    unchanged: &[String],
    outcomes: Option<&Value>,
    ws_activation: WebsocketActivation,
) -> Result<Option<(String, JobError)>, JobError> {
    let mut failed = None;
    for (role, before) in &target.roles {
        let status = match outcomes.map(|o| &o[role]) {
            _ if unchanged.contains(&format!("role:{role}")) => "active",
            Some(o) if o["status"] == "converged" || o["status"] == "unchanged" => "active",
            Some(o) if o["status"] == "failed" => {
                failed = Some((
                    role.clone(),
                    JobError::from_parts(
                        o["error"].as_str().unwrap_or("failed").into(),
                        o["error_code"].as_str().map(str::to_owned),
                        None,
                    ),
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
            && ws_activation == WebsocketActivation::AfterListener
            && status == "active"
        {
            continue;
        }
        set_role_status(&target.node, role, before, status).await?;
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::{
        HELD, JobError, JobResult, Plan, Prepared, Target, WebsocketActivation, apply_ready, db,
        failed_outcome, needs_runtime_converge, record_node_outcome,
    };
    use orbit_hub_core::converge::PlannedTool;
    use orbit_proto::state::NodeState;
    use serde_json::{Value, json};
    use std::{collections::HashMap, time::Instant};

    // Full plans include the agent Tool even when the heartbeat matches the pin.
    async fn full_converge(current: &[bool], failing: usize) -> HashMap<usize, JobResult> {
        let targets: Vec<_> = (0..current.len())
            .map(|i| Target {
                node: format!("n{i}"),
                roles: vec![],
                tools: true,
            })
            .collect();
        let mut work = Plan::default();
        work.tools.push(PlannedTool {
            id: 1,
            manager: db::tools::ORBIT_MANAGER.into(),
        });
        let ready = current
            .iter()
            .map(|&agent_already_current| Prepared {
                started: Instant::now(),
                work: work.clone(),
                observed_at: None,
                agent_already_current,
            })
            .enumerate()
            .collect();
        let started = &std::cell::Cell::new(0);
        let rollout = apply_ready(&targets, None, None, ready, |(i, _)| async move {
            started.set(started.get() + 1);
            tokio::task::yield_now().await;
            let result = if i == failing {
                Err(JobError::from("failed"))
            } else {
                Ok(json!({}))
            };
            (i, result)
        });
        tokio::pin!(rollout);
        assert!(futures::poll!(&mut rollout).is_pending());
        assert_eq!(
            started.get(),
            2,
            "both independent nodes start before either finishes"
        );
        let results: HashMap<_, _> = rollout.await.collect();
        assert_eq!(results[&failing].as_ref().unwrap_err().message(), "failed");
        results
    }

    #[tokio::test]
    async fn full_converge_runs_current_agents_together_even_if_one_fails() {
        let results = full_converge(&[true, true], 0).await;
        assert!(results[&1].is_ok());
    }

    #[tokio::test]
    async fn full_converge_holds_only_other_agent_changes() {
        let results = full_converge(&[true, false, false], 1).await;
        assert!(results[&0].is_ok());
        let held = failed_outcome(results[&2].as_ref().unwrap_err());
        assert_eq!(held["error_code"], HELD);
        assert_eq!(held["held_by"]["node"], "n1");
    }

    #[tokio::test]
    async fn full_converge_single_agent_change_does_not_hold_current_node() {
        let results = full_converge(&[false, true], 0).await;
        assert!(results[&1].is_ok());
    }

    fn prepared(roles: &[&str], agent_change: bool) -> Prepared {
        let mut work = Plan {
            roles: roles.iter().map(|r| (*r).to_owned()).collect(),
            ..Plan::default()
        };
        if agent_change {
            work.tools.push(PlannedTool {
                id: 1,
                manager: db::tools::ORBIT_MANAGER.into(),
            });
        }
        Prepared {
            started: Instant::now(),
            work,
            observed_at: None,
            agent_already_current: false,
        }
    }

    #[tokio::test]
    async fn provider_cli_host_problems_allow_agent_rollout_and_serving_host() {
        let problems = [
            "conn.host_conn_server_busy",
            "conn.host_conn_server_ambiguous",
            "conn.host_conn_server_missing",
            "conn.host_conn_server_unavailable",
            "conn.host_conn_server_check_inconclusive",
            "conn.host_conn_server_changed",
            "conn.host_conn_server_not_running",
            "conn.host_conn_server_unreachable",
            "conn.host_conn_server_address_invalid",
            "conn.environment_mismatch",
            "conn.host_conn_server_launchd_disabled",
            "conn.host_conn_server_launchd_unsupported",
            "conn.host_conn_server_launchd_condition_unmet",
            "conn.host_conn_server_restart_failed",
            "conn.provider_refresh_pending",
            "conn.provider_install_failed",
        ];
        let targets = problems.map(|code| Target {
            node: code.into(),
            roles: vec![],
            tools: true,
        });
        let ready = (0..targets.len())
            .map(|i| (i, prepared(&[], true)))
            .collect();
        let results = apply_ready(&targets, problems.last().copied(), None, ready, |(i, _)| {
            let target = &targets[i];
            async move {
                let receipt = json!({"roles":{}, "provider_cli_problem":problems[i]});
                let mut out = json!({});
                let result =
                    record_node_outcome(target, &receipt, &mut out, WebsocketActivation::Immediate)
                        .await
                        .map(|()| out);
                (i, result)
            }
        })
        .await
        .collect::<HashMap<_, _>>();
        for (i, problem) in problems.iter().enumerate() {
            let result = results[&i].as_ref().unwrap();
            assert_eq!(result["problems"], json!([problem]));
            assert_eq!(result["roles"], json!({}));
        }
    }

    #[tokio::test]
    async fn provider_cli_host_problem_does_not_mask_role_failure() {
        let target = Target {
            node: "fixture".into(),
            roles: vec![("app-dev".into(), "active".into())],
            tools: true,
        };
        let receipt = json!({
            "roles": {"app-dev":{"status":"failed","error":"install failed"}},
            "provider_cli_problem":"conn.host_conn_server_busy"
        });
        let error = record_node_outcome(
            &target,
            &receipt,
            &mut json!({}),
            WebsocketActivation::Immediate,
        )
        .await
        .unwrap_err();
        assert_eq!(error.message(), "role app-dev: install failed");
    }

    /// Applies `ready` and returns each node's result with the order the nodes started and finished in.
    async fn sequence(
        ready: Vec<Prepared>,
        failing: Option<usize>,
    ) -> (HashMap<usize, JobResult>, Vec<String>) {
        sequence_with_serving(ready, None, None, failing).await
    }

    async fn sequence_with_serving(
        ready: Vec<Prepared>,
        serving: Option<&str>,
        prior_failure: Option<(usize, Value)>,
        failing: Option<usize>,
    ) -> (HashMap<usize, JobResult>, Vec<String>) {
        let failure = failing.map(|i| (i, JobError::from("failed")));
        sequence_with_failures(ready, serving, prior_failure, failure.as_slice()).await
    }

    async fn sequence_with_failures(
        ready: Vec<Prepared>,
        serving: Option<&str>,
        prior_failure: Option<(usize, Value)>,
        failures: &[(usize, JobError)],
    ) -> (HashMap<usize, JobResult>, Vec<String>) {
        let targets: Vec<_> = (0..ready.len())
            .map(|i| Target {
                node: format!("n{i}"),
                roles: vec![],
                tools: true,
            })
            .collect();
        let events = &std::cell::RefCell::new(Vec::new());
        let results = apply_ready(
            &targets,
            serving,
            prior_failure,
            ready.into_iter().enumerate().collect(),
            |(i, _)| async move {
                events.borrow_mut().push(format!("start n{i}"));
                tokio::task::yield_now().await;
                events.borrow_mut().push(format!("end n{i}"));
                let result = match failures.iter().find(|(node, _)| *node == i) {
                    Some((_, error)) => Err(error.clone()),
                    None => Ok(json!({})),
                };
                (i, result)
            },
        )
        .await
        .collect();
        (results, events.take())
    }

    /// A node that converges `nats` reloads the broker the other nodes' orders travel through: it starts only after
    /// every other node finished, and alone.
    #[tokio::test]
    async fn broker_work_converges_alone_after_every_other_node() {
        let (results, events) = sequence(
            vec![
                prepared(&["nats", "vpn"], false),
                prepared(&["database"], false),
                prepared(&["app-dev"], false),
            ],
            None,
        )
        .await;
        assert!(results.values().all(Result::is_ok));
        let broker_start = events.iter().position(|e| e == "start n0").unwrap();
        assert_eq!(broker_start, events.len() - 2, "{events:?}");
        assert_eq!(events.last().unwrap(), "end n0");
    }

    /// The broker host keeps the agent canary order: a failed agent change on a node before it holds its own agent
    /// change, and a broker host whose agent change fails holds the others.
    #[tokio::test]
    async fn a_broker_host_keeps_the_agent_canary_hold() {
        let (results, events) = sequence(
            vec![prepared(&["app-dev"], true), prepared(&["nats"], true)],
            Some(0),
        )
        .await;
        let held = failed_outcome(results[&1].as_ref().unwrap_err());
        assert_eq!(held["error_code"], HELD);
        assert_eq!(held["held_by"]["node"], "n0");
        assert!(!events.contains(&"start n1".to_owned()), "{events:?}");

        let (results, _) = sequence(vec![prepared(&["nats"], true)], Some(0)).await;
        assert_eq!(results[&0].as_ref().unwrap_err().message(), "failed");
    }

    fn active_orders() -> JobError {
        JobError::coded(super::tools::AGENT_UPDATE_BUSY, "orders still running")
            .with_details(json!({"busy_reason": "active_orders"}))
    }

    #[tokio::test]
    async fn active_orders_pass_the_canary_to_the_next_agent_change() {
        let (results, events) = sequence_with_failures(
            vec![
                prepared(&[], true),
                prepared(&[], true),
                prepared(&[], true),
            ],
            None,
            None,
            &[(0, active_orders())],
        )
        .await;
        assert_eq!(
            events,
            [
                "start n0", "end n0", "start n1", "end n1", "start n2", "end n2"
            ]
        );
        let busy = failed_outcome(results[&0].as_ref().unwrap_err());
        assert_eq!(busy["busy_reason"], "active_orders");
        assert!(results[&1].is_ok() && results[&2].is_ok());
    }

    #[tokio::test]
    async fn active_orders_do_not_hold_brokers_or_the_serving_host() {
        let (results, events) = sequence_with_failures(
            vec![
                prepared(&[], true),
                prepared(&["nats"], true),
                prepared(&["hub"], true),
            ],
            Some("n2"),
            None,
            &[(0, active_orders()), (1, active_orders())],
        )
        .await;
        assert_eq!(
            events,
            [
                "start n0", "end n0", "start n1", "end n1", "start n2", "end n2"
            ]
        );
        assert!(results[&2].is_ok());
    }

    #[tokio::test]
    async fn a_failed_replacement_canary_holds_broker_and_serving_host() {
        let (results, events) = sequence_with_failures(
            vec![
                prepared(&[], true),
                prepared(&[], true),
                prepared(&["nats"], true),
                prepared(&["hub"], true),
            ],
            Some("n3"),
            None,
            &[
                (0, active_orders()),
                (
                    1,
                    JobError::coded("tool.agent_swap_unconfirmed", "unconfirmed"),
                ),
            ],
        )
        .await;
        assert_eq!(events, ["start n0", "end n0", "start n1", "end n1"]);
        for i in [2, 3] {
            let held = failed_outcome(results[&i].as_ref().unwrap_err());
            assert_eq!(held["error_code"], HELD);
            assert_eq!(held["held_by"]["node"], "n1");
            assert_eq!(held["held_by"]["error_code"], "tool.agent_swap_unconfirmed");
        }
    }

    /// The serving host runs alone last, after canary, peer agent changes, ordinary nodes, and
    /// broker reloads have all succeeded, even when it appears first in the target list.
    #[tokio::test]
    async fn serving_host_converges_alone_last_after_every_other_node() {
        let (results, events) = sequence_with_serving(
            vec![
                prepared(&["hub"], true),
                prepared(&["app-dev"], true),
                prepared(&["app-prod"], true),
                prepared(&["database"], false),
                prepared(&["nats"], false),
            ],
            Some("n0"),
            None,
            None,
        )
        .await;
        assert!(results.values().all(Result::is_ok));
        let serving_start = events.iter().position(|e| e == "start n0").unwrap();
        assert_eq!(serving_start, events.len() - 2, "{events:?}");
        assert_eq!(events.last().unwrap(), "end n0");
    }

    /// Any non-serving failure (peer agent change, non-agent role work, or preparation failure)
    /// holds the serving host without starting it, naming the failing node in `held_by`.
    #[tokio::test]
    async fn serving_host_is_held_when_any_other_node_fails() {
        // Non-canary peer fails an agent change after the canary succeeded.
        let (results, events) = sequence_with_serving(
            vec![
                prepared(&["app-dev"], true),
                prepared(&["app-prod"], true),
                prepared(&[], true),
            ],
            Some("n2"),
            None,
            Some(1),
        )
        .await;
        assert!(results[&0].is_ok());
        assert!(results[&1].is_err());
        let held = failed_outcome(results[&2].as_ref().unwrap_err());
        assert_eq!(held["status"], "held");
        assert_eq!(held["error_code"], HELD);
        assert_eq!(held["held_by"]["node"], "n1");
        assert!(!events.contains(&"start n2".to_owned()), "{events:?}");

        // Canary fails: both peer and serving host point at the canary, never at a held peer.
        let (results, events) = sequence_with_serving(
            vec![
                prepared(&["app-dev"], true),
                prepared(&["app-prod"], true),
                prepared(&["hub"], true),
            ],
            Some("n2"),
            None,
            Some(0),
        )
        .await;
        let held = failed_outcome(results[&2].as_ref().unwrap_err());
        assert_eq!(held["error_code"], HELD);
        assert_eq!(held["held_by"]["node"], "n0");
        assert!(!events.contains(&"start n2".to_owned()), "{events:?}");

        // Non-agent node fails role work: serving host is still held.
        let (results, events) = sequence_with_serving(
            vec![prepared(&["database"], false), prepared(&["hub"], false)],
            Some("n1"),
            None,
            Some(0),
        )
        .await;
        let held = failed_outcome(results[&1].as_ref().unwrap_err());
        assert_eq!(held["error_code"], HELD);
        assert_eq!(held["held_by"]["node"], "n0");
        assert!(!events.contains(&"start n1".to_owned()), "{events:?}");

        // Prior preparation failure on another node holds the serving host too.
        let (results, events) = sequence_with_serving(
            vec![prepared(&[], false), prepared(&["hub"], true)],
            Some("n1"),
            Some((
                0,
                json!({"node": "n0", "error_code": "node.role_conflict", "busy_reason": null}),
            )),
            None,
        )
        .await;
        let held = failed_outcome(results[&1].as_ref().unwrap_err());
        assert_eq!(held["error_code"], HELD);
        assert_eq!(held["held_by"]["node"], "n0");
        assert_eq!(held["held_by"]["error_code"], "node.role_conflict");
        assert!(!events.contains(&"start n1".to_owned()), "{events:?}");

        // Alone in the batch, the serving host runs normally.
        let (results, events) =
            sequence_with_serving(vec![prepared(&["hub"], true)], Some("n0"), None, None).await;
        assert!(results[&0].is_ok());
        assert_eq!(events, ["start n0", "end n0"]);
    }

    /// A second pass after the broker converged: it reports `nats` in sync, so the plan holds no role, the node is not
    /// sequenced as a broker host and it gets no order, so the broker gets no reload.
    #[test]
    fn an_in_sync_broker_plans_no_reload_on_a_second_pass() {
        use orbit_hub_core::converge::{Desired, plan};
        let desired = Desired {
            roles: vec!["nats".into(), "vpn".into()],
            ..Default::default()
        };
        let mut state = report(None, true);
        state.role_settings = Some(desired.role_settings.clone());
        state.roles = desired
            .roles
            .iter()
            .map(|r| {
                (
                    r.clone(),
                    serde_json::from_value(json!({"planned": "p", "applied": "q", "drift": []}))
                        .unwrap(),
                )
            })
            .collect();
        let first = plan(&desired, Some(&state), None, false);
        assert_eq!(first.roles, ["vpn", "nats"]);
        assert!(super::reloads_broker(&Prepared {
            started: Instant::now(),
            work: first,
            observed_at: None,
            agent_already_current: false,
        }));
        for role in state.roles.values_mut() {
            role.applied = Some(role.planned.clone());
        }
        let second = plan(&desired, Some(&state), None, false);
        assert!(second.is_empty(), "{second:?}");
        assert_eq!(second.unchanged, ["role:vpn", "role:nats"]);
        assert!(!super::reloads_broker(&Prepared {
            started: Instant::now(),
            work: second,
            observed_at: None,
            agent_already_current: false,
        }));
    }

    fn report(runtimes: Option<&str>, app_dev_in_sync: bool) -> NodeState {
        let applied = if app_dev_in_sync { "p" } else { "q" };
        serde_json::from_value(json!({
            "node": "n1", "observed_at": chrono::Utc::now(), "tools": {}, "settings": "s",
            "roles": {"app-dev": {"planned": "p", "applied": applied, "drift": ["service orbit-proxy.service"]}},
            "runtimes": runtimes,
        }))
        .unwrap()
    }

    /// Only a differing runtime set converges before an Instance create, deploy or transfer: unrelated role drift, such
    /// as the layout change after an agent upgrade, waits for a deliberate `node:converge`.
    #[test]
    fn only_a_differing_runtime_set_converges_before_an_instance_order() {
        assert!(!needs_runtime_converge(
            Some(&report(Some("d"), false)),
            "d"
        ));
        assert!(!needs_runtime_converge(Some(&report(Some("d"), true)), "d"));
        assert!(needs_runtime_converge(
            Some(&report(Some("old"), true)),
            "d"
        ));
        // An agent that reports no set predates versioned runtimes, and a node without a fresh report is left alone.
        assert!(!needs_runtime_converge(Some(&report(None, false)), "d"));
        assert!(!needs_runtime_converge(None, "d"));
    }
}
