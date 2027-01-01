//! instance:logs: the newest lines of the Instance's Laravel log, redacted against its stored `.env` values. With
//! `follow=true` the response streams them and every new line until the client closes it (Orbit's
//! `InstanceLogsController`; the three log-stream endpoints are folded into `follow`). The agent reads a development
//! Instance's container, and a production Instance's live release with its shared volume (`flavor`).

use axum::{
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use laravel::container::Inject;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::json;

use super::{find, project_of};
use crate::{
    AppState,
    api::{ApiError, ApiResult, data},
    db::{self, instances as idb},
    operations::{self, instances::application},
    redact,
};

/// The most lines one read returns, and the default (Orbit's `InstanceLogsRequest`).
const MAX_LINES: u32 = 1000;
const DEFAULT_LINES: u32 = 100;

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get("instance:logs", "/instances/{instance}/logs", logs);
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
        return Err(ApiError::validation("lines", "must be between 1 and 1000"));
    }
    let i = find(&id).await?;
    if idb::vm_template(i.id).await?.is_some()
        || db::get_node(&i.node)
            .await?
            .is_some_and(|node| node.platform != "linux")
    {
        return Err(ApiError::conflict(
            "instance.logs_unsupported",
            format!(
                "instance {} runs on a macOS VM and does not support container logs",
                i.id
            ),
        ));
    }
    if i.container.is_none() {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            format!("instance {} has no container yet", i.id),
        ));
    }
    crate::api::require_named_node_online(&state, &i.node, "node.unavailable").await?;
    let p = project_of(&i).await?;
    let app = application(&i, &p);
    let values = redact::values(Some(&i.environment));
    if q.follow == Some(true) {
        let mut source = log_params(&i, &app);
        source["type"] = json!("instance");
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
    let out = operations::send_action(&state, &i.node, action::INSTANCE_LOGS, {
        let mut params = log_params(&i, &app);
        params["lines"] = json!(lines);
        params
    })
    .await
    .map_err(|m| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "instance.logs_failed",
            m.to_string(),
        )
    })?;
    let text = redact::log_text(out["logs"].as_str().unwrap_or_default(), &values);
    Ok(data(json!({"id": i.id, "name": i.name, "lines": lines, "logs": text})).into_response())
}

/// What names the log on the agent: the Instance, its application folder, and `flavor: "production"` for a production
/// Instance's live release (a development container's log without it).
fn log_params(i: &crate::db::instances::Instance, application: &str) -> serde_json::Value {
    let mut params = json!({"instance_id": i.id, "application": application});
    if i.is_production() {
        params["flavor"] = json!("production");
    }
    params
}
