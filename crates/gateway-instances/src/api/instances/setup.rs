//! `instance:setup` (`POST /instances/{instance}/setup`): runs the Project's setup steps in an active development
//! Instance, every step from the start of the list, and stops at the first failure (Orbit's `instance:setup`). Orbit ran
//! it on host checkouts only; the agent runs the list in the Instance's container.

use axum::{extract::Path, response::Response};
use laravel::container::Inject;
use orbit_proto::action;
use serde_json::json;

use super::find;
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{instances as idb, instances::status},
    operations::{self, JobResult, db_err, instances as ops, require_online, send_action},
};

pub use orbit_gateway_core::operations::kinds::INSTANCE_SETUP as SETUP;

/// Refuses a production Instance, one that is not active, and one another Operation holds.
pub(super) async fn start(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (op, instance_id) = crate::api::transaction(async || {
        let i = find(&id).await?;
        if i.is_production() || i.status != status::ACTIVE {
            return Err(ApiError::conflict(
                "instance.setup_unavailable",
                format!("instance {} is not an active development Instance", i.id),
            ));
        }
        if crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("another Operation holds instance {}", i.id),
            ));
        }
        if i.power == idb::power::ASLEEP {
            operations::power::guard_external_wake(i.id).await?;
        }
        let op = operations::record(&i.node, SETUP, json!({"instance_id": i.id})).await?;
        Ok((op, i.id))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| job(s, instance_id));
    Ok(accepted(op))
}

async fn job(state: AppState, id: i64) -> JobResult {
    let (i, p) = ops::load(id).await?;
    require_online(&state, &i.node).await?;
    operations::power::ensure_awake(&state, &i, Some("setup-wake")).await?;
    // Load the encrypted Project list at dispatch. Admission and the Operation hold only the Instance ID.
    let steps = idb::setup_steps(p.id).await.map_err(db_err)?;
    send_action(
        &state,
        &i.node,
        action::INSTANCE_SETUP,
        json!({
            "instance_id": i.id,
            "instance_name": i.name,
            "application": ops::application(&i, &p),
            "steps": steps,
        }),
    )
    .await
}
