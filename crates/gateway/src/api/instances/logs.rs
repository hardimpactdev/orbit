//! instance:logs: the newest lines of the Instance's Laravel log, redacted against its stored `.env` values. With
//! `follow=true` the response streams them and every new line until the client closes it (Orbit's
//! `InstanceLogsController`; the three log-stream endpoints are folded into `follow`).

use axum::{
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::Deserialize;
use serde_json::json;

use super::{find, project_of};
use crate::{
    AppState,
    api::{ApiError, ApiResult, data},
    operations::{self, instances::application},
    redact,
};

/// The most lines one read returns, and the default (Orbit's `InstanceLogsRequest`).
const MAX_LINES: u32 = 1000;
const DEFAULT_LINES: u32 = 100;

pub fn routes(route: &mut Router) {
    route.get("/instances/{instance}/logs", logs);
}

#[derive(Deserialize)]
struct LogsQuery {
    lines: Option<u32>,
    follow: Option<bool>,
}

async fn logs(
    state: Inject<AppState>,
    Path(id): Path<String>,
    query: Result<Query<LogsQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(q) = query?;
    let lines = q.lines.unwrap_or(DEFAULT_LINES);
    if !(1..=MAX_LINES).contains(&lines) {
        return Err(ApiError::validation("lines: must be between 1 and 1000"));
    }
    let i = find(&id).await?;
    if i.container.is_none() {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            format!("instance {} has no container yet", i.id),
        ));
    }
    operations::require_online(&state, &i.node)
        .await
        .map_err(|m| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "node.unavailable", m))?;
    let p = project_of(&i).await?;
    let app = application(&i, &p);
    let values = redact::values(Some(&i.environment));
    if q.follow == Some(true) {
        let source = json!({"type": "instance", "instance_id": i.id, "application": app});
        return crate::logs::follow(
            &state,
            &i.node,
            source,
            lines,
            values,
            "instance.logs_failed",
        )
        .await;
    }
    let out = operations::send_action(
        &state,
        &i.node,
        action::INSTANCE_LOGS,
        json!({"instance_id": i.id, "application": app, "lines": lines}),
    )
    .await
    .map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, "instance.logs_failed", m))?;
    let text = redact::log_text(out["logs"].as_str().unwrap_or_default(), &values);
    Ok(data(json!({"id": i.id, "name": i.name, "lines": lines, "logs": text})).into_response())
}
