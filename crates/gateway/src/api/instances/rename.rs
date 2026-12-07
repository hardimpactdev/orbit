//! instance:rename (Orbit's `RenameInstanceRequest` and `RenameInstanceAction`): records the branch the Instance's
//! checkout follows, and replaces the domain of its own Route, which the node's Caddy then serves (`route.update`).

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde_json::Value;

use super::{project_of, rules, settled, view};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, data, projects::rules::Errors, routes as route_api},
    db::{instances as idb, routes as rdb},
};

pub fn routes(route: &mut Router) {
    route.post("/instances/{instance}/rename", rename);
}

struct Rename {
    branch: Option<String>,
    domain: Option<String>,
}

fn validate(body: Value) -> ApiResult<Rename> {
    let Value::Object(body) = body else {
        return Err(ApiError::validation(
            "body: the request body must be a JSON object",
        ));
    };
    if let Some(k) = body.keys().find(|k| *k != "branch" && *k != "domain") {
        return Err(ApiError::validation(format!(
            "{k}: is not a supported member"
        )));
    }
    if body.is_empty() {
        return Err(ApiError::validation("body: Provide branch or domain."));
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
        rules::check_branch(&mut e, b);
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

/// 200 with the Instance when only the branch changes; 202 with the `route.update` Operation when the domain does.
async fn rename(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let r = validate(body)?;
    let i = settled(&id, "instance.rename_inactive").await?;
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
        op = Some(route_api::start_update(&state, own, domain, publication).await?);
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
