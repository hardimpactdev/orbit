//! The deployment history (`instance:deployment:list`, `instance:deployment:show`): what the Gateway recorded for each
//! deploy and rollback, newest first. It reads no node.

use axum::extract::Path;
use serde_json::{Value, json};

use super::find;
use crate::{
    api::{ApiError, ApiResult, data},
    db::deployments::{self as ddb, Deployment},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "instance:deployment:list",
        "/instances/{instance}/deployments",
        list,
    );
    route.get(
        "instance:deployment:show",
        "/deployments/{deployment}",
        show,
    );
}

fn view(d: &Deployment) -> Value {
    json!({
        "id": d.id,
        "instance_id": d.instance_id,
        "operation": d.operation,
        "kind": d.kind,
        "release": d.release(),
        "branch": d.branch,
        "commit": d.commit,
        "from_commit": d.from_commit,
        "started_at": d.started_at,
        "finished_at": d.finished_at,
        "duration_seconds": d.duration_seconds(),
        "status": d.status,
        "failed_step": d.failed_step,
        "error_code": d.error_code,
        "selected_release": d.selected_release.as_deref().map(|c| c.get(..12).unwrap_or(c)),
        "triggered_by": d.origin,
        "best_effort_steps": d.best_effort_steps,
    })
}

async fn list(Path(id): Path<String>) -> ApiResult {
    let i = find(&id).await?;
    let rows = ddb::for_instance(i.id).await?;
    Ok(data(rows.iter().map(view).collect::<Vec<_>>()))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    let not_found = || ApiError::not_found(format!("deployment {id} not found"));
    let n: i64 = id.parse().map_err(|_| not_found())?;
    let d = ddb::get(n).await?.ok_or_else(not_found)?;
    let mut v = view(&d);
    v["events"] = d.events.clone();
    Ok(data(v))
}
