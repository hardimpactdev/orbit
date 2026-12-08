//! A Project's teardown steps: named bash commands that `instance.destroy` runs in a dev Instance, in order, as `agent`
//! in the workspace, before the container goes. The list keeps the setup step rules (unique token names, 1 to 900
//! seconds and 240 by default, at most 32 steps whose timeouts total at most 3,600 seconds, `before` and `after`),
//! without `inputs`. A command is 1 to 16 KiB without NUL, a secret: it is stored encrypted and shown in full only to
//! callers with the token.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::setup_steps::{DEFAULT_TIMEOUT, ListStep, check_list, check_timeout, place, valid_name};
use crate::{
    api::{ApiError, ApiResult, data, projects::find_project},
    db::steps::{self as sdb, TeardownStep},
};

/// The longest command, in bytes (Orbit's `LifecycleStep`).
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
const LABEL: &str = "teardown step";

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "instance:teardown-step:list",
        "/projects/{project}/teardown-steps",
        list,
    );
    route.post(
        "instance:teardown-step:create",
        "/projects/{project}/teardown-steps",
        create,
    );
    route.patch(
        "instance:teardown-step:update",
        "/projects/{project}/teardown-steps/{step}",
        update,
    );
    route.delete(
        "instance:teardown-step:destroy",
        "/projects/{project}/teardown-steps/{step}",
        destroy,
    );
    route.http_only("instance:teardown-step:list");
    route.http_only("instance:teardown-step:create");
    route.http_only("instance:teardown-step:update");
    route.http_only("instance:teardown-step:destroy");
}

/// 1 to 16 KiB without NUL.
pub(crate) fn check_command(c: &str) -> Result<(), ApiError> {
    if c.is_empty() || c.len() > MAX_COMMAND_BYTES || c.contains('\0') {
        return Err(ApiError::validation(
            "command",
            format!("must be 1 to {MAX_COMMAND_BYTES} bytes without NUL"),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    command: String,
    timeout_seconds: Option<i64>,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    command: Option<String>,
    timeout_seconds: Option<i64>,
    before: Option<String>,
    after: Option<String>,
}

fn not_found(name: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "teardown_step.not_found",
        format!("teardown step {name} not found"),
    )
}

async fn list(Path(project): Path<String>) -> ApiResult {
    let p = find_project(&project).await?;
    Ok(data(sdb::teardown_steps(p.id).await?))
}

async fn create(
    Path(project): Path<String>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        if !valid_name(&b.name) {
            return Err(ApiError::validation(
                "name",
                "must be 1 to 63 lowercase letters, digits or inner hyphens",
            ));
        }
        check_command(&b.command)?;
        let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
        check_timeout(timeout)?;
        let step = TeardownStep {
            name: b.name.clone(),
            command: b.command,
            timeout_seconds: timeout,
        };
        let mut steps = sdb::teardown_steps(p.id).await?;
        place(
            &mut steps,
            step.clone(),
            b.before.as_deref(),
            b.after.as_deref(),
            LABEL,
        )?;
        check_list(steps.iter().map(ListStep::timeout), LABEL)?;
        sdb::save_teardown_steps(p.id, &steps).await?;
        Ok((StatusCode::CREATED, data(step)).into_response())
    })
    .await
}

async fn update(
    Path((project, name)): Path<(String, String)>,
    body: Result<Json<UpdateBody>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        if b.command.is_none()
            && b.timeout_seconds.is_none()
            && b.before.is_none()
            && b.after.is_none()
        {
            return Err(ApiError::validation("body", "provide at least one change"));
        }
        if let Some(c) = &b.command {
            check_command(c)?;
        }
        if let Some(t) = b.timeout_seconds {
            check_timeout(t)?;
        }
        let mut steps = sdb::teardown_steps(p.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let mut step = steps.remove(at);
        if let Some(c) = b.command {
            step.command = c;
        }
        if let Some(t) = b.timeout_seconds {
            step.timeout_seconds = t;
        }
        if b.before.is_none() && b.after.is_none() {
            steps.insert(at, step.clone());
        } else {
            place(
                &mut steps,
                step.clone(),
                b.before.as_deref(),
                b.after.as_deref(),
                LABEL,
            )?;
        }
        check_list(steps.iter().map(ListStep::timeout), LABEL)?;
        sdb::save_teardown_steps(p.id, &steps).await?;
        Ok(data(step))
    })
    .await
}

async fn destroy(Path((project, name)): Path<(String, String)>) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let mut steps = sdb::teardown_steps(p.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let removed = steps.remove(at);
        sdb::save_teardown_steps(p.id, &steps).await?;
        Ok(data(removed))
    })
    .await
}
