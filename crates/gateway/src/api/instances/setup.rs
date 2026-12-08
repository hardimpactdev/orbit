//! `instance:setup` (`POST /instances/{instance}/setup`): runs the Project's setup steps in an active development
//! Instance, every step from the start of the list, and stops at the first failure (Orbit's `instance:setup`). Orbit ran
//! it on host checkouts only; every Omega Instance is a container, so the agent runs the list there. The list is the
//! one recorded when the Operation starts.

use axum::{extract::Path, response::Response};
use laravel::container::Inject;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{find, project_of};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{instances as idb, instances::status},
    operations::{self, JobResult, db_err, instances as ops, require_online, send_action},
};

/// The Operation kind.
pub const SETUP: &str = "instance.setup";

/// Refuses a production Instance, one that is not active, and one another Operation holds.
/// The admitted setup steps (whose commands may hold secrets) live only in the Operation's task,
/// never in `operations.params`.
pub(super) async fn start(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (op, instance_id, admitted) = crate::api::transaction(async || {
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
        let p = project_of(&i).await?;
        let steps = idb::setup_steps(p.id).await?;
        let op = operations::record(&i.node, SETUP, json!({"instance_id": i.id})).await?;
        let admitted =
            serde_json::to_value(steps).map_err(|e| laravel::Error::msg(e.to_string()))?;
        Ok((op, i.id, admitted))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| job(s, admitted, instance_id));
    Ok(accepted(op))
}

/// As Orbit: a list that changed since admission is refused, so the run never mixes two lists.
async fn job(state: AppState, admitted: Value, id: i64) -> JobResult {
    let (i, p) = ops::load(id).await?;
    let now = serde_json::to_value(idb::setup_steps(p.id).await.map_err(db_err)?)
        .map_err(|e| e.to_string())?;
    if now != admitted {
        return Err(
            "instance.step_not_admitted: the Project's setup steps changed after admission; run the setup again"
                .into(),
        );
    }
    require_online(&state, &i.node).await?;
    operations::power::ensure_awake(&state, &i, Some("setup-wake")).await?;
    send_action(
        &state,
        &i.node,
        action::INSTANCE_SETUP,
        json!({
            "instance_id": i.id,
            "instance_name": i.name,
            "application": ops::application(&i, &p),
            "steps": now,
        }),
    )
    .await
}
