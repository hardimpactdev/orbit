//! The deployment history (`instance:deployment:list`, `instance:deployment:show`): what the Hub recorded for each
//! deploy and rollback, newest first. It reads no node.
//!
//! `deployment:list` has the production deploys of every Instance that the caller may read, by when they finished.

use axum::{
    Extension,
    extract::{Path, Query, rejection::QueryRejection},
};
use laravel::container::Inject;
use orbit_extension::insights::FinishedPlace;
use serde::Deserialize;
use serde_json::{Value, json};

use super::find;
use crate::{
    AppState,
    access::{self, Caller},
    api::{
        ApiError, ApiResult, data, encode_cursor, finished_place, finished_window, page, page_limit,
    },
    db::deployments::{self as ddb, Deployment, ProductionFilter},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "instance:deployment:list",
        "/instances/{instance}/deployments",
        list,
    );
    route.get("deployment:list", "/deployments", finished);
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

#[derive(Deserialize)]
struct Finished {
    status: String,
    finished_from: String,
    finished_before: String,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn finished(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<Finished>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let succeeded = match q.status.as_str() {
        ddb::status::SUCCEEDED => true,
        ddb::status::FAILED => false,
        _ => {
            let message = "status must be succeeded or failed";
            return Err(ApiError::validation("status", message));
        }
    };
    let window = finished_window(Some(&q.finished_from), Some(&q.finished_before))?
        .ok_or_else(|| ApiError::validation("finished_from", "finished_from is required"))?;
    let after = match q.cursor.as_deref() {
        None => None,
        Some(cursor) => {
            let place = finished_place(cursor, &window)?;
            let id = place.id.parse();
            let id = id.map_err(|_| ApiError::validation("cursor", "invalid cursor"))?;
            Some((place.at, id))
        }
    };
    let nodes = access::instance_nodes(&state, &caller).await?;
    let filter = ProductionFilter {
        succeeded,
        window,
        nodes: nodes.as_deref(),
        after,
    };
    let mut rows = ddb::finished_production(&filter, limit + 1).await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows.last().filter(|_| more).map(|(at, deploy)| {
        let place = FinishedPlace {
            at: at.clone(),
            id: deploy.id.to_string(),
        };
        encode_cursor(&place.position())
    });
    let rows: Vec<_> = rows.into_iter().map(|(_, deploy)| deploy).collect();
    Ok(page(rows, next))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    let not_found = || ApiError::not_found(format!("deployment {id} not found"));
    let n: i64 = id.parse().map_err(|_| not_found())?;
    let d = ddb::get(n).await?.ok_or_else(not_found)?;
    let mut v = view(&d);
    v["events"] = d.events.clone();
    Ok(data(v))
}
