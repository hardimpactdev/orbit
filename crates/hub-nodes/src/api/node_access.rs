//! Access grants between nodes: `node:access:add` (`PUT /nodes/{serving}/access/{consumer}`) and `node:access:remove`
//! (`DELETE` on the same path). A grant lets the consumer act on the serving node through the Hub; it changes no
//! network reachability. Both record only and contact no node, except what a removal hook revokes after the commit.

use axum::{Extension, extract::Path, http::StatusCode};
use chrono::Utc;
use laravel::{container::Inject, http::middleware::Timeout};
use serde_json::json;

use super::{ApiError, ApiResult, data, nodes::find_node};
use crate::{AppState, access, bus_link, db::access as adb};

pub fn routes(route: &mut super::Api<'_>) {
    route
        .put("node:access:add", "/nodes/{node}/access/{consumer}", add)
        .middleware(Timeout::after(access::REVOKE_ROUTE_TIMEOUT));
    route
        .delete(
            "node:access:remove",
            "/nodes/{node}/access/{consumer}",
            remove,
        )
        .middleware(Timeout::after(access::REVOKE_ROUTE_TIMEOUT));
}

/// Repeating a grant that exists succeeds with `already_exists`.
async fn add(
    state: Inject<AppState>,
    Path((serving, consumer)): Path<(String, String)>,
) -> ApiResult {
    let _claim = state.locks.claim_node_access([&*consumer, &*serving]).await;
    let added = super::transaction(async || {
        find_node(&serving).await?;
        find_node(&consumer).await?;
        for node in [&consumer, &serving] {
            if crate::db::node_removal::claimed(node).await? {
                return Err(ApiError::conflict(
                    "node.removing",
                    format!("Node {node} is being removed."),
                ));
            }
        }
        Ok(adb::add_grant(&consumer, &serving, Utc::now()).await?)
    })
    .await?;
    // The consumer's person hears the Hub over the bus from now on. Also for a grant that exists: an earlier request may
    // have failed here.
    if state.is_serving_node(&serving) && bus_link::sync(&state).await.is_err() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "bus.unavailable",
            "The grant is recorded, and the message bus did not confirm it. Repeat the request.",
        ));
    }
    Ok(data(json!({
        "consumer_node": {"name": consumer},
        "serving_node": {"name": serving},
        "already_exists": !added,
    })))
}

/// Deletes the grant and runs every removal hook's `removed` in the same transaction, so nothing that depends on the
/// grant outlives it. After the commit each hook's `revoke` runs, also when the grant was already absent, so running the
/// removal again finishes a revoke that failed. A failed revoke answers 502 `node_access.revoke_failed`; the grant
/// stays deleted.
///
/// `self_lockout` is true when the caller removed its own grant to the Hub node.
async fn remove(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    Path((serving, consumer)): Path<(String, String)>,
) -> ApiResult {
    let _claim = state.locks.claim_revoking([&*consumer, &*serving]).await?;
    let hooks = &state.access_hooks;
    let (removed, self_lockout) = super::transaction(async || {
        find_node(&serving).await?;
        find_node(&consumer).await?;
        if !adb::remove_grant(&consumer, &serving).await? {
            return Ok((false, false));
        }
        for hook in hooks.iter() {
            hook.removed(&consumer, &serving).await?;
        }
        let self_lockout = caller.node == consumer
            && access::hub_node(&state).await?.as_deref() == Some(serving.as_str())
            && !access::has_hub_authority(&state, &consumer).await?;
        Ok((true, self_lockout))
    })
    .await?;
    access::revoke_identity(
        &state,
        &consumer,
        access::Revocation::Grant { serving: &serving },
    )
    .await
    .map_err(|error| {
        // Keep the hooks' `failures` next to the grant's two nodes.
        error
            .with_detail("consumer_node", json!({"name": consumer}))
            .with_detail("serving_node", json!({"name": serving}))
    })?;
    Ok(data(json!({
        "consumer_node": {"name": consumer},
        "serving_node": {"name": serving},
        "already_absent": !removed,
        "self_lockout": self_lockout,
    })))
}
