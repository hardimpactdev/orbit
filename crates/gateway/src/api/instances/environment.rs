//! `env:sync` (`POST /instances/{instance}/environment/sync`) of a production Instance: the live release gets the
//! `.env` the Gateway renders, its configuration cache again and a web server reload, and its running Processes that
//! restart on deploy restart (Orbit's production `env:sync`). A development Instance syncs its keys in place through
//! the env family's `instance.connection_environment`.

use axum::{extract::Path, response::Response};
use laravel::{container::Inject, routing::Router};
use serde_json::json;

use super::{accepted, find, idb, status};
use crate::{
    AppState,
    api::{ApiError, ApiResult},
    operations::{self, production as ops},
};

pub fn routes(route: &mut Router) {
    route.post("/instances/{instance}/environment/sync", sync);
}

async fn sync(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let i = crate::api::transaction(async || {
        let i = find(&id).await?;
        if !i.is_production() {
            return Err(ApiError::conflict(
                "env.sync_unsupported",
                format!("instance {} is no production Instance", i.id),
            ));
        }
        if i.status != status::ACTIVE
            || idb::busy(i.id, &crate::operations::instances::holding_kinds()).await?
        {
            return Err(ApiError::conflict(
                "instance.lifecycle_busy",
                format!("instance {} is {} or busy", i.id, i.status),
            ));
        }
        if i.release_live.is_none() {
            return Err(ApiError::conflict(
                "process.target_inactive",
                format!("instance {} has no live release", i.id),
            ));
        }
        Ok(i)
    })
    .await?;
    let id = i.id;
    let op = operations::start(
        &state,
        &i.node,
        ops::ENV_SYNC,
        json!({"instance_id": id}),
        move |s| ops::sync_environment(s, id),
    )
    .await?;
    Ok(accepted(op))
}
