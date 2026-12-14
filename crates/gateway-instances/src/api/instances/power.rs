//! instance:sleep and instance:wake (Orbit's `InstancePowerController`). A visit to a sleeping Instance never comes
//! here: the node's agent wakes it on its own `wake.sock` and tells the Gateway afterwards ([`crate::power_notices`]).

use std::time::Duration;

use axum::{extract::Path, response::Response};
use laravel::container::Inject;
use orbit_gateway_operations::instance_wake;
use serde_json::json;

use super::{active_unbusy, find};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, defined_answer, operations::accepted_record},
    db::{self, instances as idb},
    operations::{self, instances as ops, power},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("instance:sleep", "/instances/{instance}/sleep", sleep);
    route.defined(&instance_wake::OPERATION, wake);
}

/// Records and runs a caller's `instance.sleep` or `instance.wake` for Instance `id`: the running Operation.
async fn start(state: &AppState, id: &str, kind: &'static str) -> ApiResult<db::Operation> {
    // The check and the record share one transaction, so two requests cannot both pass the check.
    let op = crate::api::transaction(async || {
        let i = find(id).await?;
        active_unbusy(&i, "instance.lifecycle_conflict").await?;
        if i.is_production() && i.release_live.is_none() {
            return Err(ApiError::conflict(
                "instance.release_unavailable",
                "The Instance has no live release.",
            ));
        }
        Ok(operations::record(&i.node, kind, json!({"instance_id": i.id})).await?)
    })
    .await?;
    let id = op.input["instance_id"]
        .as_i64()
        .expect("the recorded input names the Instance");
    operations::run(state, op.clone(), move |s| async move {
        if kind == power::SLEEP {
            power::sleep(s, id).await
        } else {
            power::wake(s, id).await
        }
    });
    Ok(op)
}

/// Starts instance.sleep: the agent freezes the container, or stops it when its memory does not fit in swap.
async fn sleep(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    Ok(accepted(start(&state, &id, power::SLEEP).await?))
}

/// Starts instance.wake: the agent resumes or boots the container and waits until it serves. Answers the running
/// Operation as `instance_wake` defines its `202`. A keyed retry is replayed before this handler runs.
async fn wake(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let op = accepted_record(start(&state, &id, power::WAKE).await?)?;
    Ok(defined_answer(
        &instance_wake::OPERATION,
        202,
        instance_wake::to_body(&op),
    ))
}

/// Wakes sleeping development Instance `i` for a request that needs its container running (`instance:rename` with a
/// `branch` reads its checkout), as a visit does: an `instance.wake` Operation holds the Instance, so no sleep, visit or
/// other change of it runs beside the wake. `409 instance.lifecycle_busy` while another Operation holds it. Answers once
/// the wake ended, with the wake's error when it failed; an awake Instance needs none.
pub(super) async fn wake_held(
    state: &AppState,
    i: &idb::Instance,
) -> ApiResult<Result<(), String>> {
    let op = crate::api::transaction(async || {
        if crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
            return Err(ApiError::conflict(
                "instance.lifecycle_busy",
                "The Instance is busy with another lifecycle operation.",
            ));
        }
        let now = idb::get(i.id)
            .await?
            .ok_or_else(|| ApiError::not_found("No Instance matches this identifier."))?;
        if now.power != idb::power::ASLEEP {
            return Ok(None);
        }
        Ok(Some(
            operations::record(&now.node, power::WAKE, json!({"instance_id": now.id})).await?,
        ))
    })
    .await?;
    let Some(op) = op else {
        return Ok(Ok(()));
    };
    let (op_id, instance) = (op.id, i.id);
    // The wake's end is a release of the lock map.
    let mut ended = state
        .locks
        .releases(Some(Duration::from_secs(power::READY_SECONDS + 15)));
    operations::run(state, op, move |s| power::wake(s, instance));
    loop {
        let op = db::get_operation(op_id)
            .await?
            .ok_or_else(|| ApiError::not_found("The Gateway lost the wake Operation."))?;
        match op.status {
            db::Status::Succeeded => return Ok(Ok(())),
            db::Status::Failed | db::Status::Cancelled => {
                return Ok(Err(op.error.unwrap_or_default()));
            }
            db::Status::Queued | db::Status::Running => {
                if !ended.next().await {
                    return Ok(Err(format!(
                        "the wake (Operation {op_id}) is still running"
                    )));
                }
            }
        }
    }
}
