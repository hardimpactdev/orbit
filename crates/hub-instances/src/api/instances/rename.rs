//! instance:rename (Orbit's `RenameInstanceRequest` and `RenameInstanceAction`): records the branch the Instance's
//! checkout follows, and replaces the domain of its own Route, which the node's Caddy then serves (`route.update`).

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{project_of, rules, settled, view};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, data, projects::rules::Errors, routes as route_api},
    db::{self, instances as idb, routes as rdb},
    operations,
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("instance:rename", "/instances/{instance}/rename", rename);
}

struct Rename {
    branch: Option<String>,
    domain: Option<String>,
}

fn validate(body: Value) -> ApiResult<Rename> {
    let Value::Object(body) = body else {
        return Err(ApiError::validation(
            "body",
            "the request body must be a JSON object",
        ));
    };
    if let Some(k) = body.keys().find(|k| *k != "branch" && *k != "domain") {
        return Err(ApiError::validation(k, "is not a supported member"));
    }
    if body.is_empty() {
        return Err(ApiError::validation("body", "Provide branch or domain."));
    }
    let mut e = Errors::default();
    let text = |e: &mut Errors, key: &str| match body.get(key) {
        None => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => {
            e.add(key, "The field must be a nonempty string.");
            None
        }
    };
    let branch = text(&mut e, "branch");
    if let Some(b) = &branch {
        rules::check_branch(&mut e, "branch", b);
    }
    let domain = text(&mut e, "domain").and_then(|d| {
        let normalized = route_api::normalize_domain(&d);
        if normalized.is_none() {
            e.add("domain", "The Route domain is invalid.");
        }
        normalized
    });
    e.finish()?;
    Ok(Rename { branch, domain })
}

/// Ported from `php:RenameInstanceAction::verify`: a development Instance's checkout on its node must currently have
/// `branch` checked out, verified live via `instance.source_read` on the online node.
async fn verify_branch(state: &AppState, i: &idb::Instance, branch: &str) -> ApiResult<()> {
    let offline = || {
        ApiError::conflict(
            "instance.branch_not_checked_out",
            "Orbit can't verify the checkout: the Node agent is offline. Try again when the agent reports.",
        )
    };
    let node = db::get_node(&i.node).await?.ok_or_else(offline)?;
    crate::api::require_online_at_request(state, &node, offline)?;
    // The checkout is read in the running container: an `instance.wake` Operation wakes it first and holds the
    // Instance meanwhile.
    super::power::wake_held(state, i).await?.map_err(|err| {
        ApiError::conflict(
            "instance.branch_not_checked_out",
            format!("Orbit can't verify the checkout: {err}"),
        )
    })?;
    let source = operations::send_action(
        state,
        &i.node,
        action::INSTANCE_SOURCE_READ,
        json!({"instance_id": i.id}),
    )
    .await
    .map_err(|err| {
        ApiError::conflict(
            "instance.branch_not_checked_out",
            format!("Orbit can't verify the checkout: {err}"),
        )
    })?;
    if source["branch"].as_str() != Some(branch) {
        return Err(ApiError::conflict(
            "instance.branch_not_checked_out",
            format!(
                "The checkout has not checked out {branch}. Check it out, then run instance:rename again."
            ),
        ));
    }
    Ok(())
}

/// 200 with the Instance when only the branch changes; 202 with the `route.update` Operation when the domain does.
async fn rename(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let r = validate(body)?;
    let i = settled(&id, "instance.rename_inactive").await?;
    if let Some(branch) = &r.branch {
        verify_branch(&state, &i, branch).await?;
    }
    let mut op = None;
    if let Some(domain) = r.domain.filter(|d| i.domain.as_ref() != Some(d)) {
        let unsupported = || {
            ApiError::conflict(
                "instance.rename_unsupported",
                "The Instance has no Route domain to replace.",
            )
        };
        let current = i.domain.as_deref().ok_or_else(unsupported)?;
        let own = rdb::for_instance(i.id)
            .await?
            .into_iter()
            .find(|r| r.domain == current)
            .ok_or_else(unsupported)?;
        let publication = own.publication.clone();
        op = Some(route_api::start_update(&state, own, domain, publication, None).await?);
    }
    if let Some(branch) = &r.branch {
        idb::rename(i.id, Some(branch), None, Utc::now()).await?;
    }
    Ok(match op {
        Some(op) => accepted(op),
        None => {
            let i = idb::get(i.id).await?.expect("the Instance exists");
            let p = project_of(&i).await?;
            let conn = crate::db::conn::get(i.id).await?;
            data(view(i, &p, conn)).into_response()
        }
    })
}
