//! Runs an action on a node as a recorded operation.

use std::time::Duration;

use chrono::Utc;
use orbit_omega_proto::{ActionRequest, ActionResult, subject};
use uuid::Uuid;

use crate::{
    AppState,
    db::{self, Operation, Status},
};

/// How long the Gateway waits for an agent to answer an action.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Records an operation, sends the action to the node over NATS, and stores the outcome.
pub async fn run(
    state: &AppState,
    node: &str,
    kind: &str,
    params: serde_json::Value,
) -> rusqlite::Result<Operation> {
    let mut op = Operation {
        id: Uuid::new_v4(),
        node: node.into(),
        kind: kind.into(),
        params,
        status: Status::Running,
        result: None,
        error: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&state.db.lock().unwrap(), &op)?;

    let req = ActionRequest {
        id: op.id,
        kind: op.kind.clone(),
        params: op.params.clone(),
    };
    match request(state, node, &req).await {
        Ok(res) if res.ok => {
            op.status = Status::Succeeded;
            op.result = Some(res.output);
        }
        Ok(res) => {
            op.status = Status::Failed;
            op.result = (!res.output.is_null()).then_some(res.output);
            op.error = Some(res.error.unwrap_or_else(|| "action failed".into()));
        }
        Err(err) => {
            op.status = Status::Failed;
            op.error = Some(err);
        }
    }
    op.finished_at = Some(Utc::now());
    db::finish_operation(&state.db.lock().unwrap(), &op)?;
    Ok(op)
}

async fn request(
    state: &AppState,
    node: &str,
    req: &ActionRequest,
) -> Result<ActionResult, String> {
    use async_nats::client::RequestErrorKind;

    let payload = serde_json::to_vec(req).map_err(|e| format!("encode request: {e}"))?;
    let msg = state
        .nats
        .send_request(
            subject::action(node),
            async_nats::Request::new()
                .payload(payload.into())
                .timeout(Some(ACTION_TIMEOUT)),
        )
        .await
        .map_err(|err| match err.kind() {
            RequestErrorKind::TimedOut => format!(
                "node {node} did not answer within {}s",
                ACTION_TIMEOUT.as_secs()
            ),
            RequestErrorKind::NoResponders => format!("node {node} is not connected"),
            _ => format!("request failed: {err}"),
        })?;
    let res: ActionResult =
        serde_json::from_slice(&msg.payload).map_err(|e| format!("invalid reply: {e}"))?;
    if res.id != req.id {
        return Err(format!(
            "reply id {} does not match operation {}",
            res.id, req.id
        ));
    }
    Ok(res)
}
