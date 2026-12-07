//! Operations: recorded, async units of work. A start records the Operation as `running`,
//! spawns its job and returns at once; the job's outcome finishes it.

pub mod attach;
pub mod instances;

use std::{future::Future, time::Duration};

use chrono::{DateTime, Utc};
use orbit_proto::{ActionRequest, ActionResult, ONLINE_WINDOW_SECS, action, subject};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    db::{self, Operation, Status},
};

/// How long the Gateway waits for an agent to answer an action.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the Gateway waits for `role.add` and `role.remove`, which download and install software.
pub const ROLE_ACTION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long the Gateway waits for an Instance phase: a container copy or image start, a checkout, or the setup steps
/// (at most 540 s together, as Orbit bounds them).
pub const INSTANCE_ACTION_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long the Gateway waits for a Process unit change: systemd may wait out a unit's stop
/// timeout before it starts it again.
pub const PROCESS_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the Gateway waits for `instance.connection_environment`: a device change, a `.env` edit and unit restarts.
pub const ATTACH_ACTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The answer timeout for an action kind.
pub fn action_timeout(kind: &str) -> Duration {
    match kind {
        action::ROLE_ADD | action::ROLE_REMOVE => ROLE_ACTION_TIMEOUT,
        action::INSTANCE_CREATE
        | action::INSTANCE_RUN_STEPS
        | action::INSTANCE_START
        | action::INSTANCE_SEED
        | action::INSTANCE_DESTROY => INSTANCE_ACTION_TIMEOUT,
        action::PROCESS_CREATE
        | action::PROCESS_START
        | action::PROCESS_STOP
        | action::PROCESS_RESTART
        | action::PROCESS_DESTROY => PROCESS_ACTION_TIMEOUT,
        // Restarting the Instance's units may take up to 2 minutes.
        action::INSTANCE_CONNECTION_ENVIRONMENT => ATTACH_ACTION_TIMEOUT,
        _ => ACTION_TIMEOUT,
    }
}

/// How often node.add checks for the first heartbeat.
const HEARTBEAT_POLL: Duration = Duration::from_secs(1);

/// Operation kinds.
pub mod kind {
    pub const NODE_ADD: &str = "node.add";
    pub const NODE_REMOVE: &str = "node.remove";
    pub const ROLE_ADD: &str = "node.role_add";
    pub const ROLE_REMOVE: &str = "node.role_remove";
    pub const ACTION: &str = "node.action";
    pub const PROCESS_CREATE: &str = "process.create";
    pub const PROCESS_START: &str = "process.start";
    pub const PROCESS_STOP: &str = "process.stop";
    pub const PROCESS_RESTART: &str = "process.restart";
    pub const PROCESS_DESTROY: &str = "process.destroy";
    pub const PROCESS_INSTALL_INSTANCE_DEFINITIONS: &str = "process.install_instance_definitions";
}

pub type JobResult = Result<Value, String>;

pub mod processes;

/// Records a running Operation and spawns `job` for it.
pub fn start<Fut>(
    state: &AppState,
    node: &str,
    kind: &str,
    input: Value,
    job: impl FnOnce(AppState) -> Fut,
) -> rusqlite::Result<Operation>
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    let op = record(&state.db.lock().unwrap(), node, kind, input)?;
    run(state, op.clone(), job);
    Ok(op)
}

/// Records a running Operation on `conn`, so a caller can check and record under one lock.
/// [`run`] then starts its job.
pub fn record(
    conn: &rusqlite::Connection,
    node: &str,
    kind: &str,
    input: Value,
) -> rusqlite::Result<Operation> {
    let op = Operation {
        id: Uuid::new_v4(),
        node: node.into(),
        kind: kind.into(),
        input,
        status: Status::Running,
        result: None,
        error: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(conn, &op)?;
    Ok(op)
}

/// Spawns the job of an Operation [`record`] stored.
pub fn run<Fut>(state: &AppState, op: Operation, job: impl FnOnce(AppState) -> Fut)
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    spawn(state, op, job(state.clone()));
}

fn spawn(
    state: &AppState,
    mut op: Operation,
    job: impl Future<Output = JobResult> + Send + 'static,
) {
    let state = state.clone();
    tokio::spawn(async move {
        let outcome = job.await;
        match outcome {
            Ok(result) => {
                op.status = Status::Succeeded;
                op.result = (!result.is_null()).then_some(result);
            }
            Err(error) => {
                op.status = Status::Failed;
                op.error = Some(error);
            }
        }
        op.finished_at = Some(Utc::now());
        tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, status = op.status.as_str(), error = ?op.error, "operation finished");
        if let Err(err) = db::finish_operation(&state.db.lock().unwrap(), &op) {
            tracing::error!(%err, id = %op.id, "store operation outcome");
        }
    });
}

/// After a Gateway restart: resume node.add waits, fail every other running Operation.
pub fn resume(state: &AppState) -> rusqlite::Result<()> {
    let running = db::running_operations(&state.db.lock().unwrap())?;
    for mut op in running {
        if op.kind == kind::NODE_ADD {
            let deadline = op.created_at + state.node_add_timeout;
            tracing::info!(id = %op.id, node = %op.node, "resuming node.add");
            let job = node_add(state.clone(), op.node.clone(), deadline);
            spawn(state, op, job);
        } else {
            op.status = Status::Failed;
            op.error = Some("interrupted: the Gateway restarted".into());
            op.finished_at = Some(Utc::now());
            let conn = state.db.lock().unwrap();
            db::finish_operation(&conn, &op)?;
            instances::interrupted(&conn, &op)?;
        }
    }
    db::processes::fail_unfinished(&state.db.lock().unwrap(), Utc::now())?;
    Ok(())
}

pub fn is_online(last_seen: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last_seen.is_some_and(|seen| (now - seen).num_seconds() < ONLINE_WINDOW_SECS)
}

pub(crate) fn db_err(err: rusqlite::Error) -> String {
    tracing::error!(%err, "database error in operation");
    "database error".into()
}

fn load_node(state: &AppState, name: &str) -> Result<Option<db::Node>, String> {
    db::get_node(&state.db.lock().unwrap(), name).map_err(db_err)
}

/// node.add: waits for the node's first heartbeat, then sends `role.add` for each pending role.
pub async fn node_add(state: AppState, name: String, deadline: DateTime<Utc>) -> JobResult {
    let node = loop {
        match load_node(&state, &name)? {
            None => return Err(format!("node {name} was removed")),
            Some(n) if n.last_seen.is_some() => break n,
            Some(_) => {}
        }
        if Utc::now() >= deadline {
            return Err(format!(
                "no heartbeat from node {name} within {}s",
                state.node_add_timeout.num_seconds()
            ));
        }
        tokio::time::sleep(HEARTBEAT_POLL).await;
    };
    let mut roles = Vec::new();
    for role in node.roles.iter().filter(|r| r.status != "active") {
        apply_role(&state, &name, &role.role).await?;
        roles.push(role.role.clone());
    }
    Ok(json!({"version": node.version, "roles_added": roles}))
}

/// node.role_add: the agent acknowledges `role.add`; the role becomes active, or failed.
pub async fn role_add(state: AppState, node: String, role: String) -> JobResult {
    apply_role(&state, &node, &role).await
}

async fn apply_role(state: &AppState, node: &str, role: &str) -> JobResult {
    let res = match require_online(state, node) {
        Ok(()) => send_action(state, node, action::ROLE_ADD, json!({"role": role})).await,
        Err(e) => Err(e),
    };
    let status = if res.is_ok() { "active" } else { "failed" };
    db::set_role(&state.db.lock().unwrap(), node, role, status, Utc::now()).map_err(db_err)?;
    res.map_err(|e| format!("role {role}: {e}"))
}

/// node.role_remove: the agent acknowledges `role.remove`; then the role is deleted. On
/// failure the role keeps the status it had before.
pub async fn role_remove(
    state: AppState,
    node: String,
    role: String,
    previous: String,
) -> JobResult {
    let res = match require_online(&state, &node) {
        Ok(()) => send_action(&state, &node, action::ROLE_REMOVE, json!({"role": role})).await,
        Err(e) => Err(e),
    };
    let conn = state.db.lock().unwrap();
    match &res {
        Ok(_) => db::delete_role(&conn, &node, &role).map_err(db_err)?,
        Err(_) => db::set_role(&conn, &node, &role, &previous, Utc::now()).map_err(db_err)?,
    }
    res
}

/// node.remove: an online node gets `node.remove` (its agent stops itself); then the
/// node and its roles are deleted. An offline node is deleted without contact.
pub async fn node_remove(state: AppState, node: String) -> JobResult {
    let Some(n) = load_node(&state, &node)? else {
        return Err(format!("node {node} not found"));
    };
    let agent = if is_online(n.last_seen, Utc::now()) {
        Some(send_action(&state, &node, action::NODE_REMOVE, json!({})).await?)
    } else {
        None
    };
    db::delete_node(&state.db.lock().unwrap(), &node).map_err(db_err)?;
    Ok(json!({"contacted": agent.is_some(), "agent": agent}))
}

/// node.action (debugging): sends any other action kind and returns its output.
pub async fn node_action(state: AppState, node: String, kind: String, params: Value) -> JobResult {
    send_action(&state, &node, &kind, params).await
}

pub(crate) fn require_online(state: &AppState, node: &str) -> Result<(), String> {
    match load_node(state, node)? {
        None => Err(format!("node {node} not found")),
        Some(n) if !is_online(n.last_seen, Utc::now()) => Err(format!("node {node} is offline")),
        Some(_) => Ok(()),
    }
}

/// Sends one action to a node over NATS and returns its output.
pub async fn send_action(state: &AppState, node: &str, kind: &str, params: Value) -> JobResult {
    use async_nats::client::RequestErrorKind;

    let timeout = action_timeout(kind);
    let req = ActionRequest {
        id: Uuid::new_v4(),
        kind: kind.into(),
        params,
    };
    let payload = serde_json::to_vec(&req).map_err(|e| format!("encode request: {e}"))?;
    let msg = state
        .nats
        .send_request(
            subject::action(&state.subject_prefix, node),
            async_nats::Request::new()
                .payload(payload.into())
                .timeout(Some(timeout)),
        )
        .await
        .map_err(|err| match err.kind() {
            RequestErrorKind::TimedOut => {
                format!("node {node} did not answer within {}s", timeout.as_secs())
            }
            RequestErrorKind::NoResponders => format!("node {node} is not connected"),
            _ => format!("request failed: {err}"),
        })?;
    let res: ActionResult =
        serde_json::from_slice(&msg.payload).map_err(|e| format!("invalid reply: {e}"))?;
    if res.id != req.id {
        return Err(format!(
            "reply id {} does not match action {}",
            res.id, req.id
        ));
    }
    if res.ok {
        Ok(res.output)
    } else {
        Err(res.error.unwrap_or_else(|| "action failed".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_actions_wait_longer() {
        assert_eq!(action_timeout(action::ROLE_ADD), ROLE_ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::ROLE_REMOVE), ROLE_ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::PING), ACTION_TIMEOUT);
        assert_eq!(action_timeout(action::NODE_REMOVE), ACTION_TIMEOUT);
        assert_eq!(
            action_timeout(action::INSTANCE_RUN_STEPS),
            INSTANCE_ACTION_TIMEOUT
        );
        assert_eq!(
            action_timeout(action::PROCESS_RESTART),
            PROCESS_ACTION_TIMEOUT
        );
        assert_eq!(action_timeout(action::PROCESS_LOGS), ACTION_TIMEOUT);
    }
}
