//! instance:sleep and instance:wake (Orbit's `InstancePowerController`). A visit to a sleeping Instance never comes
//! here: the node's agent wakes it on its own `wake.sock` and tells the Hub afterwards ([`crate::power_notices`]).

use std::time::Duration;

use axum::{extract::Path, response::Response};
use laravel::container::Inject;
use orbit_hub_shared_operations::instance_wake;
use orbit_proto::instance::{AgentHomeFile, INSTANCE_VM_LIMIT_REACHED};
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
        if kind == power::WAKE {
            power::guard_external_wake(i.id).await?;
        }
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
            power::wake(s, id, None).await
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
            return Err(busy());
        }
        record_wake(i.id, false).await
    })
    .await?;
    match op {
        Some(op) => Ok(run_wake(state, op, None)
            .await?
            .map_err(|error| error.message)),
        None => Ok(Ok(())),
    }
}

/// How long a task step's wake waits for another Operation that holds the task Instance: as long as Tasks waits for
/// the task Instance's own create.
const TASK_HOLD_WAIT: Duration = Duration::from_hours(2);

/// Wakes sleeping task Instance `id` for a Tasks step that needs it (`task/park-and-wake`). Unlike [`wake_held`], it
/// waits for an Operation that holds the Instance to end, on the lock map, before it wakes; and the wake waits until the
/// Instance's Conn Server answers, so the step's first turn, check or export is not refused. An Instance that is not
/// asleep needs no wake. `503 instance.wake_failed` with the wake's error when it fails, and when the Instance stayed
/// held for [`TASK_HOLD_WAIT`]. `429 instance.task_capacity_reached`, with nothing recorded or sent, when the Instance
/// fell asleep after its wake was admitted without `task_slots`: Tasks asks for them and comes again. `files` are the current agent home files of a macOS task VM ([`power::wake`]).
pub async fn wake_for_task(state: &AppState, id: i64, files: Vec<AgentHomeFile>) -> ApiResult<()> {
    let op = loop {
        if !ops::wait_until_free(state, id, &ops::busy_kinds(), TASK_HOLD_WAIT).await {
            return Err(wake_failed(format!(
                "instance {id} stayed busy with another lifecycle operation"
            )));
        }
        // The hold is checked again with the record, so a holder that started meanwhile is waited for too.
        let recorded = crate::api::transaction(async || {
            if crate::operations::instances::busy(id, &ops::busy_kinds()).await {
                return Ok(None);
            }
            let op = record_wake(id, true).await?;
            if let Some(op) = &op
                && crate::extensions::wake_lacks_task_slots(id, &op.node).await?
            {
                return Err(ApiError::new(
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
                    format!("Instance {id} fell asleep and holds none of its node's task slots."),
                ));
            }
            Ok(Some(op))
        })
        .await?;
        if let Some(op) = recorded {
            break op;
        }
    };
    let Some(op) = op else {
        return Ok(());
    };
    run_wake(state, op, Some(files)).await?
}

/// Starts putting awake task Instance `id` to sleep for Tasks (`task/park-and-wake`), freeze only: an `instance.sleep`
/// Operation that freezes a Linux container without stopping it, or stops a macOS VM.
/// Answers the running Operation at once; it holds the Instance until it ends, and fails with
/// `instance.sleep_would_stop` when the memory does not fit in swap and `action.unknown` from a node agent without the
/// freeze-only sleep. Refuses at once with `409 instance.lifecycle_busy` while another Operation holds the Instance.
/// An Instance that is not awake needs no sleep (`None`). A Hub restart
/// resumes the Operation ([`crate::operations::resumable`]), so the Instance stays held until the node's answer is
/// recorded.
pub async fn sleep_for_task(state: &AppState, id: i64) -> ApiResult<Option<db::Operation>> {
    let op = crate::api::transaction(async || {
        let i = idb::get(id)
            .await?
            .ok_or_else(|| ApiError::not_found("No Instance matches this identifier."))?;
        active_unbusy(&i, "instance.lifecycle_conflict").await?;
        if i.is_production() || i.power != idb::power::AWAKE {
            return Ok(None);
        }
        Ok(Some(
            operations::record(&i.node, power::SLEEP, power::frozen_input(i.id)).await?,
        ))
    })
    .await?;
    if let Some(op) = &op {
        operations::run(state, op.clone(), move |s| power::sleep_frozen(s, id));
    }
    Ok(op)
}

fn busy() -> ApiError {
    ApiError::conflict(
        "instance.lifecycle_busy",
        "The Instance is busy with another lifecycle operation.",
    )
}

fn wake_failed(message: String) -> ApiError {
    ApiError::new(
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "instance.wake_failed",
        message,
    )
}

/// Records an `instance.wake` of Instance `id` when it sleeps, inside the caller's admission transaction; `None` when
/// it does not sleep.
async fn record_wake(id: i64, for_task: bool) -> ApiResult<Option<db::Operation>> {
    let now = idb::get(id)
        .await?
        .ok_or_else(|| ApiError::not_found("No Instance matches this identifier."))?;
    if now.power != idb::power::ASLEEP {
        return Ok(None);
    }
    if !for_task {
        power::guard_external_wake(id).await?;
    }
    Ok(Some(
        operations::record(&now.node, power::WAKE, json!({"instance_id": now.id})).await?,
    ))
}

/// Runs recorded wake `op` and answers once it ended, with the wake's error when it failed. `task`: the wake is for a
/// task step ([`power::wake`]).
async fn run_wake(
    state: &AppState,
    op: db::Operation,
    task: Option<Vec<AgentHomeFile>>,
) -> ApiResult<Result<(), ApiError>> {
    let (op_id, instance) = (op.id, op.input["instance_id"].as_i64().unwrap_or_default());
    // The wake's end is a release of the lock map. A task step waits for the wake to end, however long the node takes
    // within its answer timeout; a request waits as long as a visit.
    let wait = if task.is_some() {
        orbit_hub_core::operations::POWER_ACTION_TIMEOUT + Duration::from_secs(15)
    } else {
        Duration::from_secs(power::READY_SECONDS + 15)
    };
    let mut ended = state.locks.releases(Some(wait));
    operations::run(state, op, move |s| power::wake(s, instance, task));
    loop {
        let op = db::get_operation(op_id)
            .await?
            .ok_or_else(|| ApiError::not_found("The Hub lost the wake Operation."))?;
        match op.status {
            db::Status::Succeeded => return Ok(Ok(())),
            db::Status::Failed | db::Status::Cancelled => {
                let message = op.error.unwrap_or_default();
                return Ok(Err(
                    if op.error_code.as_deref() == Some(INSTANCE_VM_LIMIT_REACHED) {
                        ApiError::conflict(INSTANCE_VM_LIMIT_REACHED, message)
                    } else {
                        wake_failed(message)
                    },
                ));
            }
            db::Status::Queued | db::Status::Running => {
                if !ended.next().await {
                    return Ok(Err(wake_failed(format!(
                        "the wake (Operation {op_id}) is still running"
                    ))));
                }
            }
        }
    }
}
