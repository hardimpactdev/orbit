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
            power::wake(s, id, false).await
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
        record_wake(i.id).await
    })
    .await?;
    match op {
        Some(op) => run_wake(state, op, false).await,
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
/// held for [`TASK_HOLD_WAIT`].
pub async fn wake_for_task(state: &AppState, id: i64) -> ApiResult<()> {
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
            Ok(Some(record_wake(id).await?))
        })
        .await?;
        if let Some(op) = recorded {
            break op;
        }
    };
    let Some(op) = op else {
        return Ok(());
    };
    run_wake(state, op, true).await?.map_err(wake_failed)
}

/// Puts awake task Instance `id` to sleep for Tasks (`task/park-and-wake`), freeze only: an `instance.sleep` Operation
/// that runs the agent's `instance.sleep_frozen`, so the container is frozen or keeps running, never stopped. Answers
/// once the sleep ended. Refuses at once with `409 instance.lifecycle_busy` while another Operation holds the Instance,
/// `node.unsupported_platform` for a macOS VM, and the sleep's error when it failed (`instance.sleep_would_stop` when
/// its memory does not fit in swap, `action.unknown` from a node agent without the freeze-only sleep). An Instance that
/// is not awake needs no sleep.
pub async fn sleep_for_task(state: &AppState, id: i64) -> ApiResult<()> {
    let op = crate::api::transaction(async || {
        let i = idb::get(id)
            .await?
            .ok_or_else(|| ApiError::not_found("No Instance matches this identifier."))?;
        active_unbusy(&i, "instance.lifecycle_conflict").await?;
        if idb::vm_template(id).await?.is_some() {
            return Err(ApiError::conflict(
                "node.unsupported_platform",
                "A macOS task VM cannot sleep.",
            ));
        }
        if i.is_production() || i.power != idb::power::AWAKE {
            return Ok(None);
        }
        Ok(Some(
            operations::record(
                &i.node,
                power::SLEEP,
                json!({"instance_id": i.id, "freeze_only": true}),
            )
            .await?,
        ))
    })
    .await?;
    let Some(op) = op else {
        return Ok(());
    };
    let wait = orbit_gateway_core::operations::POWER_ACTION_TIMEOUT + Duration::from_secs(15);
    let ended = run_until_ended(state, op, wait, move |s| power::sleep_frozen(s, id)).await?;
    ended.map_err(|ended| {
        let code = if ended.code.as_deref() == Some(SLEEP_WOULD_STOP) {
            SLEEP_WOULD_STOP
        } else {
            "instance.sleep_failed"
        };
        ApiError::conflict(code, ended.message)
    })
}

/// The refusal of a freeze-only sleep whose memory does not fit in swap (`orbit_power::SLEEP_WOULD_STOP`).
const SLEEP_WOULD_STOP: &str = "instance.sleep_would_stop";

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
async fn record_wake(id: i64) -> ApiResult<Option<db::Operation>> {
    let now = idb::get(id)
        .await?
        .ok_or_else(|| ApiError::not_found("No Instance matches this identifier."))?;
    if now.power != idb::power::ASLEEP {
        return Ok(None);
    }
    Ok(Some(
        operations::record(&now.node, power::WAKE, json!({"instance_id": now.id})).await?,
    ))
}

/// Runs recorded wake `op` and answers once it ended, with the wake's error when it failed. `conn`: the wake also waits
/// for the Instance's Conn Server ([`power::wake`]).
async fn run_wake(
    state: &AppState,
    op: db::Operation,
    conn: bool,
) -> ApiResult<Result<(), String>> {
    let instance = op.input["instance_id"].as_i64().unwrap_or_default();
    // A task step waits for the wake to end, however long the node takes within its answer timeout; a request waits as
    // long as a visit.
    let wait = if conn {
        orbit_gateway_core::operations::POWER_ACTION_TIMEOUT + Duration::from_secs(15)
    } else {
        Duration::from_secs(power::READY_SECONDS + 15)
    };
    Ok(
        run_until_ended(state, op, wait, move |s| power::wake(s, instance, conn))
            .await?
            .map_err(|ended| ended.message),
    )
}

/// How a power Operation that did not succeed ended: its error code and message.
struct Ended {
    code: Option<String>,
    message: String,
}

/// Runs recorded power Operation `op` with `job` and answers once it ended, or after `wait`, with how it failed.
async fn run_until_ended<F, Fut>(
    state: &AppState,
    op: db::Operation,
    wait: Duration,
    job: F,
) -> ApiResult<Result<(), Ended>>
where
    F: FnOnce(AppState) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = operations::JobResult> + Send + 'static,
{
    let op_id = op.id;
    // The Operation's end is a release of the lock map.
    let mut ended = state.locks.releases(Some(wait));
    operations::run(state, op, job);
    loop {
        let op = db::get_operation(op_id)
            .await?
            .ok_or_else(|| ApiError::not_found("The Gateway lost the power Operation."))?;
        match op.status {
            db::Status::Succeeded => return Ok(Ok(())),
            db::Status::Failed | db::Status::Cancelled => {
                return Ok(Err(Ended {
                    code: op.error_code,
                    message: op.error.unwrap_or_default(),
                }));
            }
            db::Status::Queued | db::Status::Running => {
                if !ended.next().await {
                    return Ok(Err(Ended {
                        code: None,
                        message: format!("{} (Operation {op_id}) is still running", op.kind),
                    }));
                }
            }
        }
    }
}
