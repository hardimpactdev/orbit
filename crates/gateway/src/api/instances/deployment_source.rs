//! Deployment source evidence for a production Instance (`instance:deployment-source:{head,commits,checks}`): the
//! deployment branch's head, its first-parent commits back to a base, and the gate's check runs on a commit. The
//! Gateway reads them itself; the automatic deployment tick uses the same reads.

use axum::extract::{Path, Query, rejection::QueryRejection};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::json;

use super::{deploy_steps::deployable, find, project_of, valid_commit};
use crate::{
    AppState,
    api::{ApiError, ApiResult, data},
    db::instances::Instance,
    source::{self, SourceError},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "instance:deployment-source:head",
        "/instances/{instance}/deployment-source/head",
        head,
    );
    route.get(
        "instance:deployment-source:commits",
        "/instances/{instance}/deployment-source/commits",
        commits,
    );
    route.get(
        "instance:deployment-source:checks",
        "/instances/{instance}/deployment-source/checks",
        checks,
    );
}

fn source_error(e: SourceError) -> ApiError {
    let status = match e {
        SourceError::GateUnreadable => axum::http::StatusCode::CONFLICT,
        _ => axum::http::StatusCode::BAD_GATEWAY,
    };
    ApiError::new(status, e.code(), e.to_string())
}

async fn production(id: &str) -> ApiResult<(Instance, String)> {
    let i = find(id).await?;
    deployable(&i)?;
    let branch = i.deployment_branch().expect("deployable").to_owned();
    Ok((i, branch))
}

async fn head(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult {
    let (i, branch) = production(&id).await?;
    let p = project_of(&i).await?;
    let head = source::head(&state.github_api, &p, &branch)
        .await
        .map_err(source_error)?;
    Ok(data(json!({"branch": branch, "head": head})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitsQuery {
    base: String,
}

async fn commits(
    state: Inject<AppState>,
    Path(id): Path<String>,
    q: Result<Query<CommitsQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = q.map_err(|_| ApiError::validation("base", "a full commit id is required"))?;
    if !valid_commit(&q.base) {
        return Err(ApiError::validation(
            "base",
            "must be a full lowercase hex commit id",
        ));
    }
    let (i, branch) = production(&id).await?;
    let p = project_of(&i).await?;
    let c = source::commits(&state.github_api, &p, &branch, &q.base)
        .await
        .map_err(source_error)?;
    Ok(data(c))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChecksQuery {
    commit: String,
}

async fn checks(
    state: Inject<AppState>,
    Path(id): Path<String>,
    q: Result<Query<ChecksQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = q.map_err(|_| ApiError::validation("commit", "a full commit id is required"))?;
    if !valid_commit(&q.commit) {
        return Err(ApiError::validation(
            "commit",
            "must be a full lowercase hex commit id",
        ));
    }
    let (i, _) = production(&id).await?;
    let Some(gate) = i.auto_deploy.merge_check.clone() else {
        return Ok(data(json!({"gate": null, "checks": []})));
    };
    let p = project_of(&i).await?;
    let check = source::checks(&state.github_api, &p, &q.commit, &gate)
        .await
        .map_err(source_error)?;
    Ok(data(
        json!({"gate": gate, "state": check.state, "checks": check.runs}),
    ))
}
