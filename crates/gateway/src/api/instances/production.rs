//! Production Instances: `instance:clone` (`POST /instances/{candidate}/clone`) and `instance:rollback`
//! (`POST /instances/{instance}/rollback`). `instance:deploy` and `instance:destroy` take a production Instance as they
//! take a development one.
//!
//! As in Orbit, a production Instance comes from a development candidate: the clone records it on an app-prod node with
//! its rendered `.env` and its Route, and its node makes the shared volume. Its first release is the first deploy's
//! candidate, built at the commit the clone took.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult, NewInstance, ProjectType, accepted, busy_kinds, find, idb, laravel_key,
    project_of, rdb, status, valid_domain, valid_name,
};
use crate::{
    AppState,
    db::{self, instances::DEFAULT, projects::Project},
    operations::{self, production as ops},
};

pub fn routes(route: &mut Router) {
    route.post("/instances/{instance}/clone", clone);
    route.post("/instances/{instance}/rollback", rollback);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloneBody {
    node: Option<Value>,
    name: Option<Value>,
    domain: Option<Value>,
}

/// Orbit's production `.env` render: the Project's name, `production`, debug off, the Route's URL, and for a Laravel
/// app its own new `APP_KEY`. Secrets: never shown or logged.
fn environment(p: &Project, domain: &str) -> ApiResult<Map<String, Value>> {
    let mut env = Map::new();
    env.insert("APP_NAME".into(), json!(p.name));
    env.insert("APP_ENV".into(), json!(ops::PRODUCTION));
    env.insert("APP_DEBUG".into(), json!("false"));
    env.insert("APP_URL".into(), json!(format!("https://{domain}")));
    if p.kind == ProjectType::LaravelApp.as_str() {
        env.insert("APP_KEY".into(), json!(laravel_key()?));
    }
    Ok(env)
}

fn text<'a>(e: &mut super::Errors, key: &str, v: &'a Option<Value>) -> Option<&'a str> {
    e.required_str(key, v)
}

/// Records the production Instance as `creating`, with its Route reserved, and starts instance.clone.
async fn clone(
    state: Inject<AppState>,
    Path(candidate): Path<String>,
    body: Result<Json<CloneBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let mut e = super::Errors::default();
    let node = text(&mut e, "node", &body.node).map(str::to_owned);
    let name = text(&mut e, "name", &body.name).map(str::to_owned);
    let domain = text(&mut e, "domain", &body.domain).map(str::to_owned);
    if let Some(n) = &name
        && (!valid_name(n) || n == DEFAULT)
    {
        e.add(
            "name",
            "must be 1 to 63 lowercase letters, digits or inner hyphens, and not default",
        );
    }
    if let Some(d) = &domain
        && !valid_domain(d)
    {
        e.add(
            "domain",
            "must be a lowercase domain name of at most 253 characters",
        );
    }
    e.finish()?;
    let (node, name, domain) = (
        node.expect("validated"),
        name.expect("validated"),
        domain.expect("validated"),
    );
    let instance = crate::api::transaction(async || {
        let c = find(&candidate).await?;
        if c.is_production() || c.status != status::ACTIVE || c.container.is_none() {
            return Err(ApiError::conflict(
                "instance.candidate_unavailable",
                format!("instance {} is not an active development Instance", c.id),
            ));
        }
        let p = project_of(&c).await?;
        if !super::ops::serves_web(&p) {
            return Err(ApiError::conflict(
                "instance.candidate_unavailable",
                format!(
                    "project {} serves no web pages, so it has no production Instance",
                    p.slug
                ),
            ));
        }
        let n = db::get_node(&node)
            .await?
            .ok_or_else(|| ApiError::validation(format!("node: node {node} not found")))?;
        if !n
            .roles
            .iter()
            .any(|r| r.role == "app-prod" && r.status == "active")
        {
            return Err(ApiError::conflict(
                "instance.host_unavailable",
                format!("node {} has no active app-prod role", n.name),
            ));
        }
        if idb::production_on(p.id, &n.name).await?.is_some() {
            return Err(ApiError::conflict(
                "instance.production_exists",
                format!(
                    "project {} already has a production Instance on {}",
                    p.slug, n.name
                ),
            ));
        }
        if idb::by_name(p.id, &name).await?.is_some() {
            return Err(ApiError::conflict(
                "instance.exists",
                format!("project {} already has an Instance {name}", p.slug),
            ));
        }
        let i = idb::insert(
            &NewInstance {
                project_id: p.id,
                node: n.name.clone(),
                name: name.clone(),
                branch: c.branch.clone(),
                root: c.root.clone(),
                domain: Some(domain.clone()),
                source_instance_id: None,
                environment: environment(&p, &domain)?,
            },
            Utc::now(),
        )
        .await?;
        // The candidate's recorded commit until the clone reads its workspace.
        let commit = c.starting_commit.clone().unwrap_or_default();
        idb::set_production(
            i.id,
            c.id,
            c.branch.as_deref().unwrap_or_default(),
            &commit,
            Utc::now(),
        )
        .await?;
        let suffix = format!(".{}", state.domain_suffix);
        let route = rdb::NewRoute {
            domain: domain.clone(),
            publication: if domain.ends_with(&suffix) {
                "private"
            } else {
                "public"
            }
            .into(),
            node: n.name.clone(),
            instance_id: Some(i.id),
            web_root: None,
            upstream: None,
        };
        if rdb::insert(&route, Utc::now()).await?.is_none() {
            return Err(ApiError::conflict(
                "route.target_conflict",
                format!("another Route already serves {domain}"),
            ));
        }
        Ok(i)
    })
    .await?;
    let id = instance.id;
    let input = json!({"instance_id": id, "candidate_instance_id": instance.candidate_instance_id,
        "name": instance.name});
    let op = operations::start(&state, &instance.node, ops::CLONE, input, move |s| {
        ops::clone(s, id)
    })
    .await?;
    Ok(accepted(op))
}

/// Starts instance.rollback of a production Instance with a retained release.
async fn rollback(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let i = crate::api::transaction(async || {
        let i = find(&id).await?;
        if !i.is_production() {
            return Err(ApiError::conflict(
                "instance.rollback_unsupported",
                "only a production Instance rolls back",
            ));
        }
        if i.status != status::ACTIVE || idb::busy(i.id, &busy_kinds()).await? {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("instance {} is {} or busy", i.id, i.status),
            ));
        }
        if i.release_old.is_none() {
            return Err(ApiError::conflict(
                "rollback.release_not_retained",
                format!("instance {} has no retained release", i.id),
            ));
        }
        Ok(i)
    })
    .await?;
    let id = i.id;
    let op = operations::start(
        &state,
        &i.node,
        ops::ROLLBACK,
        json!({"instance_id": id}),
        move |s| ops::rollback(s, id),
    )
    .await?;
    Ok(accepted(op))
}

#[cfg(test)]
mod tests;
