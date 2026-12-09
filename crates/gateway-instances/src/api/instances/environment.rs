//! `.env` routes: `env:update` (`PUT /instances/{instance}/environment/{key}`) and `env:sync`
//! (`POST /instances/{instance}/environment/sync`), at Orbit's paths.
//!
//! A production Instance syncs through its live release (`env.sync`, Orbit's production `env:sync`): the release gets
//! the `.env` the Gateway renders, its configuration cache again and a web server reload, and its running Processes
//! that restart on deploy restart. `env:update` of a production Instance stores the value and starts that sync; before
//! the first release the sync contacts no node and answers `release: pending`, and the first release renders the value.
//!
//! A development Instance:
//! `env:update` writes the one key's line into the Instance's `.env` and stores the value encrypted once the node wrote
//! it; a failed write stores nothing. `env:sync` writes every stored key. Both answer 202 with an
//! `instance.sync_environment` Operation ([`environment`]). Every other line of `.env` stays, so a key added by hand
//! survives; `env:sync` with `force: true` writes exactly the stored keys, as Orbit's `--force` replaces the file. A
//! value never shows in a reply, an Operation, Activity or a log. A sleeping Instance is refused (Orbit's
//! `process.target_inactive`): neither command wakes it.
//! The Instance's application `.env` is separate from the dev runtime's Orbit-managed `instance.env`.

use axum::{
    Json, extract::Path, extract::rejection::JsonRejection, http::StatusCode, response::Response,
};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::Value;

use super::attachments::settled_instance_tx;
use super::{find, status};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::instances as idb,
    operations::{self, environment, production},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("env:sync", "/instances/{instance}/environment/sync", sync);
    route.put(
        "env:update",
        "/instances/{instance}/environment/{key}",
        update,
    );
}

fn invalid(e: &environment::Invalid) -> ApiError {
    let key = e
        .key
        .as_deref()
        .map(|k| format!(", key {k}"))
        .unwrap_or_default();
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "env.configuration_invalid",
        format!(
            "the complete Instance environment configuration is invalid: rule {}{key}",
            e.rule
        ),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    value: String,
}

/// The body without echoing what it held: serde's messages may quote the value.
fn update_body(body: Result<Json<Value>, JsonRejection>) -> ApiResult<String> {
    let refused = || {
        ApiError::validation(
            "value",
            "the body must be a JSON object with one string `value`",
        )
    };
    let Json(body) = body.map_err(|_| refused())?;
    serde_json::from_value::<UpdateBody>(body)
        .map(|b| b.value)
        .map_err(|_| refused())
}

/// A production Instance whose values can change: active, with no other change running.
async fn production_settled(i: &idb::Instance) -> ApiResult<()> {
    if i.status != status::ACTIVE
        || crate::operations::instances::busy(i.id, &operations::instances::busy_kinds()).await
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            format!("instance {} is {} or busy", i.id, i.status),
        ));
    }
    Ok(())
}

/// A production Instance whose live release can take a sync: settled, with a live release.
async fn production_ready(i: &idb::Instance) -> ApiResult<()> {
    production_settled(i).await?;
    if i.release_live.is_none() {
        return Err(ApiError::conflict(
            "process.target_inactive",
            format!("instance {} has no live release", i.id),
        ));
    }
    Ok(())
}

async fn update(
    state: Inject<AppState>,
    Path((id, key)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let value = update_body(body)?;
    let found = find(&id).await?;
    if !found.is_production() {
        super::wait_for_processes(&state, found.id).await?;
    }
    if found.is_production() {
        let (instance_id, op) = crate::api::transaction(async || {
            let i = find(&id).await?;
            // Before the first release the value is only stored: the sync finds no release and the release renders it.
            production_settled(&i).await?;
            let mut after = i.environment.clone();
            after.insert(key.clone(), Value::String(value.clone()));
            environment::validate(&after).map_err(|e| invalid(&e))?;
            idb::put_environment(i.id, &key, &after[&key]).await?;
            let op = operations::record(
                &i.node,
                production::ENV_SYNC,
                serde_json::json!({"instance_id": i.id}),
            )
            .await?;
            Ok((i.id, op))
        })
        .await?;
        operations::run(&state, op.clone(), move |s| {
            production::sync_environment(s, instance_id)
        });
        return Ok(accepted(op));
    }
    let keys = vec![key];
    let (instance_id, op, set) = crate::api::transaction(async || {
        let (i, _) = settled_instance_tx(&state, &id).await?;
        let mut after = i.environment.clone();
        after.insert(keys[0].clone(), Value::String(value.clone()));
        environment::validate(&after).map_err(|e| invalid(&e))?;
        let input = environment::input(i.id, "update", &keys, false);
        let op = operations::record(&i.node, environment::KIND, input).await?;
        // The value is stored only once the node wrote it; until then only the Operation's task holds it.
        let set = serde_json::Map::from_iter([(keys[0].clone(), after[&keys[0]].clone())]);
        Ok((i.id, op, set))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| {
        environment::update(s, instance_id, set)
    });
    Ok(accepted(op))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SyncBody {
    /// Write exactly the stored keys, dropping every other line.
    #[serde(default)]
    force: bool,
}

async fn sync(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let SyncBody { force } = crate::api::optional_json(&body).map_err(|_| {
        ApiError::validation(
            "body",
            "the body must be empty or a JSON object with optional boolean `force`",
        )
    })?;
    let found = find(&id).await?;
    if found.is_production() {
        let (instance_id, op) = crate::api::transaction(async || {
            let i = find(&id).await?;
            production_ready(&i).await?;
            let op = operations::record(
                &i.node,
                production::ENV_SYNC,
                serde_json::json!({"instance_id": i.id}),
            )
            .await?;
            Ok((i.id, op))
        })
        .await?;
        operations::run(&state, op.clone(), move |s| {
            production::sync_environment(s, instance_id)
        });
        return Ok(accepted(op));
    }
    super::wait_for_processes(&state, found.id).await?;
    let (instance_id, keys, op) = crate::api::transaction(async || {
        let (i, _) = settled_instance_tx(&state, &id).await?;
        if i.environment.is_empty() {
            return Err(ApiError::conflict(
                "env.configuration_missing",
                format!("instance {} stores no environment configuration", i.id),
            ));
        }
        let keys: Vec<String> = i.environment.keys().cloned().collect();
        let op = operations::record(
            &i.node,
            environment::KIND,
            environment::input(i.id, "sync", &keys, force),
        )
        .await?;
        Ok((i.id, keys, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| {
        environment::job(s, instance_id, "sync".into(), keys, force)
    });
    Ok(accepted(op))
}
