//! Access grants between nodes: `node:access:add` (`PUT /nodes/{serving}/access/{consumer}`) and `node:access:remove`
//! (`DELETE` on the same path). A grant lets the consumer act on the serving node through the Gateway; it changes no
//! network reachability. Both record only and contact no node, except what a removal hook revokes after the commit.

use axum::{Extension, extract::Path, http::StatusCode};
use chrono::Utc;
use laravel::container::Inject;
use serde_json::json;

use super::{ApiError, ApiResult, data, nodes::find_node};
use crate::{
    AppState, access,
    db::access as adb,
    locks::{Claim, Key, ResourceKind},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.put("node:access:add", "/nodes/{node}/access/{consumer}", add);
    route.delete(
        "node:access:remove",
        "/nodes/{node}/access/{consumer}",
        remove,
    );
}

/// Repeating a grant that exists succeeds with `already_exists`.
async fn add(
    state: Inject<AppState>,
    Path((serving, consumer)): Path<(String, String)>,
) -> ApiResult {
    let _claim = claim_edge(&state, &consumer, &serving).await;
    let added = super::transaction(async || {
        find_node(&serving).await?;
        find_node(&consumer).await?;
        Ok(adb::add_grant(&consumer, &serving, Utc::now()).await?)
    })
    .await?;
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
/// `self_lockout` is true when the caller removed its own grant to the Gateway node.
async fn remove(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    Path((serving, consumer)): Path<(String, String)>,
) -> ApiResult {
    let _claim = claim_edge(&state, &consumer, &serving).await;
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
            && access::gateway_node(&state).await?.as_deref() == Some(serving.as_str())
            && !access::has_gateway_authority(&state, &consumer).await?;
        Ok((true, self_lockout))
    })
    .await?;
    for hook in hooks.iter() {
        if hook.revoke(&state, &consumer, &serving).await.is_err() {
            tracing::warn!(%consumer, %serving, "node access revoke failed");
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "node_access.revoke_failed",
                "The grant is removed, but revoking what it allowed failed; remove it again to finish.",
            )
            .with_details(json!({"consumer_node": {"name": consumer}, "serving_node": {"name": serving}})));
        }
    }
    Ok(data(json!({
        "consumer_node": {"name": consumer},
        "serving_node": {"name": serving},
        "already_absent": !removed,
        "self_lockout": self_lockout,
    })))
}

/// Keep a re-grant behind any in-flight revoke of the same edge.
async fn claim_edge(state: &AppState, consumer: &str, serving: &str) -> Claim {
    let key = Key::new(ResourceKind::NodeAccess, format!("{consumer}\0{serving}"));
    state
        .locks
        .claim([key], None)
        .await
        .expect("an untimed access claim waits until free")
}
