//! Automatic deployment of a production Instance (`instance:auto-deploy:{enable,disable,policy:update}`). The Gateway's
//! tick ([`crate::operations::auto_deploy`]) deploys each new commit of the deployment branch that passed the
//! `merge_check`; these routes turn it on (resuming after the newest history row, which clears a pause), off, and set
//! the gate. None of them touches a node or deploys anything now.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
};
use chrono::Utc;
use orbit_gateway_core::state::{AutoDeployWakeReason, wake_auto_deploy_after_commit};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{deploy_steps::deployable, find, idb, project_of, status, view as instance_view};
use crate::{
    api::{ApiError, ApiResult, data},
    db::{deployments as ddb, instances::Instance},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post(
        "instance:auto-deploy:enable",
        "/instances/{instance}/auto-deploy/enable",
        enable,
    );
    route.post(
        "instance:auto-deploy:disable",
        "/instances/{instance}/auto-deploy/disable",
        disable,
    );
    route.put(
        "instance:auto-deploy:policy:update",
        "/instances/{instance}/auto-deploy/policy",
        policy,
    );
}

/// `auto_deploy` as `instance:show` shows it. The pause and blocks are read from the history at the tick and at
/// admission; the last tick stored them in `state`.
pub(super) fn view(i: &Instance) -> Value {
    json!({
        "enabled": i.auto_deploy.enabled,
        "merge_check": i.auto_deploy.merge_check,
        "resumed_after": i.auto_deploy.resumed_after,
        "last": crate::operations::auto_deploy::public_state(i.auto_deploy.state.clone().unwrap_or(Value::Null)),
    })
}

/// An active production Instance whose Project's gate, when it has one, the Gateway can read.
fn active(i: &Instance) -> Result<(), ApiError> {
    deployable(i)?;
    if i.status != status::ACTIVE {
        return Err(ApiError::conflict(
            "deployment_config.unavailable",
            format!("instance {} is not active", i.id),
        ));
    }
    Ok(())
}

async fn answer(id: i64, warning: Option<&str>) -> ApiResult {
    let i = idb::get(id).await?.expect("the Instance exists");
    let p = project_of(&i).await?;
    let conn = crate::db::conn::get(i.id).await?;
    let mut v = instance_view(i, &p, conn);
    if let Some(w) = warning {
        v["warning"] = json!(w);
    }
    Ok(data(v))
}

/// A gate is read through the GitHub App from a github.com repository.
async fn gate_readable(i: &Instance) -> Result<(), ApiError> {
    let p = project_of(i).await?;
    let github = p
        .repository_identity
        .as_deref()
        .is_some_and(|r| r.starts_with("github.com/"));
    if p.source_access != "github_app" || !github {
        return Err(ApiError::conflict(
            "instance.auto_deploy_gate_unreadable",
            "the Project's merge check needs the GitHub App and a github.com repository",
        ));
    }
    Ok(())
}

/// Turns automatic deployment on and resumes after the newest history row, so a pause by a manual deploy or rollback
/// ends. Rolled-away commits stay blocked.
async fn enable(Path(id): Path<String>) -> ApiResult {
    let (id, gated) = crate::api::transaction(async || {
        let i = find(&id).await?;
        active(&i)?;
        if i.auto_deploy.merge_check.is_some() {
            gate_readable(&i).await?;
        }
        let last = ddb::last_id(i.id).await?;
        idb::set_auto_deploy(i.id, true, last, Utc::now()).await?;
        wake_auto_deploy_after_commit(i.id, AutoDeployWakeReason::PolicyChanged).await?;
        Ok((i.id, i.auto_deploy.merge_check.is_some()))
    })
    .await?;
    answer(
        id,
        (!gated).then_some("every new commit of the branch deploys without a merge check"),
    )
    .await
}

async fn disable(Path(id): Path<String>) -> ApiResult {
    let id = crate::api::transaction(async || {
        let i = find(&id).await?;
        deployable(&i)?;
        if i.auto_deploy.enabled {
            idb::set_auto_deploy(i.id, false, i.auto_deploy.resumed_after, Utc::now()).await?;
            wake_auto_deploy_after_commit(i.id, AutoDeployWakeReason::PolicyChanged).await?;
        }
        Ok(i.id)
    })
    .await?;
    answer(id, None).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyBody {
    /// Absent is refused; `null` clears the gate.
    #[serde(default, deserialize_with = "super::production::present")]
    merge_check: Option<Value>,
}

/// A check run name: 1 to 255 characters without control characters.
fn valid_check(c: &str) -> bool {
    (1..=255).contains(&c.chars().count()) && !c.chars().any(char::is_control) && c.trim() == c
}

/// Sets the check run (`merge_check`) whose success lets a commit deploy automatically; `null` deploys every new head.
async fn policy(
    Path(id): Path<String>,
    body: Result<Json<PolicyBody>, JsonRejection>,
) -> ApiResult {
    let Json(b) = body?;
    let gate = match b.merge_check {
        None => {
            return Err(ApiError::validation(
                "merge_check",
                "required, a check run name or null",
            ));
        }
        Some(Value::Null) => None,
        Some(Value::String(c)) if valid_check(&c) => Some(c),
        Some(_) => {
            return Err(ApiError::validation(
                "merge_check",
                "must be a check run name of 1 to 255 characters, or null",
            ));
        }
    };
    let id = crate::api::transaction(async || {
        let i = find(&id).await?;
        deployable(&i)?;
        if gate.is_some() {
            gate_readable(&i).await?;
        }
        idb::set_merge_check(i.id, gate.as_deref(), Utc::now()).await?;
        if i.auto_deploy.enabled && i.auto_deploy.merge_check != gate {
            wake_auto_deploy_after_commit(i.id, AutoDeployWakeReason::PolicyChanged).await?;
        }
        Ok(i.id)
    })
    .await?;
    answer(id, None).await
}
