//! Project schedule routes (`project:schedule:*`): a Project's named Schedule specs, found by name. Each Instance
//! created for an environment a Project schedule names gets one Schedule from it, its timer disabled.
//!
//! Rules follow Orbit's `ScheduleDefinitionRequest` and its actions: a name, one or two environments, and a spec
//! `{command, calendar, timeout_seconds}` that passes the Schedule rules. An update replaces all three. Orbit allows only
//! `production`; Omega's Instances are development ones, so `development` is allowed too, as for Project processes. The
//! command is a secret: the spec is stored encrypted and a list leaves the command out.

use axum::{
    Json,
    extract::{Extension, Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::find_project;
use crate::validation::schedule::check_spec;
use crate::{
    api::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit},
    db::schedules::{self as sdb, ProjectSchedule, ProjectScheduleSpec},
    validation::ToolCall,
};

const ENVIRONMENTS: [&str; 2] = ["production", "development"];

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "project:schedule:list",
        "/projects/{project}/schedules",
        list,
    );
    route.post(
        "project:schedule:create",
        "/projects/{project}/schedules",
        create,
    );
    route.get(
        "project:schedule:show",
        "/projects/{project}/schedules/{schedule}",
        show,
    );
    route.put(
        "project:schedule:update",
        "/projects/{project}/schedules/{schedule}",
        update,
    );
    route.delete(
        "project:schedule:destroy",
        "/projects/{project}/schedules/{schedule}",
        destroy,
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    command: String,
    calendar: String,
    timeout_seconds: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    name: String,
    environments: Vec<String>,
    spec: Spec,
}

/// The Project schedule as the API shows it; `with_command: false` leaves the command out (lists).
fn view(d: &ProjectSchedule, with_command: bool) -> Value {
    let mut spec = json!({"calendar": d.spec.calendar, "timeout_seconds": d.spec.timeout_seconds});
    if with_command {
        spec["command"] = json!(d.spec.command);
    }
    json!({
        "id": d.id,
        "project_id": d.project_id,
        "name": d.name,
        "environments": d.environments,
        "spec": spec,
    })
}

/// Checks the body; answers the name, environments and spec.
fn validate(b: Body) -> ApiResult<(String, Vec<String>, ProjectScheduleSpec)> {
    let envs = &b.environments;
    if envs.is_empty() || envs.len() > 2 {
        return Err(ApiError::validation(
            "environments",
            "must be a list of 1 or 2 environments",
        ));
    }
    if envs.iter().any(|e| !ENVIRONMENTS.contains(&e.as_str())) {
        return Err(ApiError::validation(
            "environments",
            "each must be production or development",
        ));
    }
    if envs.len() == 2 && envs[0] == envs[1] {
        return Err(ApiError::validation(
            "environments",
            "must not repeat an environment",
        ));
    }
    if !crate::validation::schedule::valid_name(&b.name) {
        return Err(ApiError::validation(
            "name",
            "must be 1 to 63 lowercase letters or digits in hyphen-joined parts",
        ));
    }
    check_spec(
        &b.name,
        &b.spec.calendar,
        &b.spec.command,
        b.spec.timeout_seconds,
    )
    .map_err(|(_, m)| ApiError::validation("spec", m))?;
    Ok((
        b.name,
        b.environments,
        ProjectScheduleSpec {
            command: b.spec.command,
            calendar: b.spec.calendar,
            timeout_seconds: b.spec.timeout_seconds,
        },
    ))
}

fn name_taken() -> ApiError {
    ApiError::conflict(
        "project_schedule.name_taken",
        "a Project schedule of this Project already uses this name",
    )
}

async fn find(project_id: i64, name: &str) -> ApiResult<ProjectSchedule> {
    sdb::get_project_schedule(project_id, name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project schedule {name} not found")))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Project schedules ordered by name, without their commands.
async fn list(
    Path(project): Path<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let p = find_project(&project).await?;
    let mut rows = sdb::list_project_schedules(p.id, after.as_deref(), limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|d| encode_cursor(&d.name))
    } else {
        None
    };
    Ok(page(
        rows.iter().map(|d| view(d, false)).collect::<Vec<_>>(),
        next,
    ))
}

async fn show(
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
) -> ApiResult {
    let p = find_project(&project).await?;
    Ok(data(view(&find(p.id, &name).await?, tool.is_none())))
}

async fn create(
    Path(project): Path<String>,
    tool: Option<Extension<ToolCall>>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        let (name, environments, spec) = validate(b)?;
        if sdb::get_project_schedule(p.id, &name).await?.is_some() {
            return Err(name_taken());
        }
        let d = ProjectSchedule {
            id: Uuid::new_v4().to_string(),
            project_id: p.id,
            name,
            environments,
            spec,
        };
        sdb::save_project_schedule(&d, Utc::now()).await?;
        Ok((StatusCode::CREATED, data(view(&d, tool.is_none()))).into_response())
    })
    .await
}

/// Replaces the name, environments and spec. Schedules already recorded from it keep their values.
async fn update(
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let stored = find(p.id, &name).await?;
        let Json(b) = body?;
        let (new_name, environments, spec) = validate(b)?;
        if new_name != stored.name && sdb::get_project_schedule(p.id, &new_name).await?.is_some() {
            return Err(name_taken());
        }
        let d = ProjectSchedule {
            id: stored.id,
            project_id: p.id,
            name: new_name,
            environments,
            spec,
        };
        sdb::save_project_schedule(&d, Utc::now()).await?;
        Ok(data(view(&d, tool.is_none())))
    })
    .await
}

async fn destroy(
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let d = find(p.id, &name).await?;
        sdb::delete_project_schedule(&d.id).await?;
        Ok(data(view(&d, tool.is_none())))
    })
    .await
}
