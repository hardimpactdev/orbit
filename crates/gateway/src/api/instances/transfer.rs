//! instance:transfer: moves a development Instance to another app-dev node (Orbit's `StartInstanceTransferAction`
//! admission; the move itself is [`crate::operations::transfer`]).

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use laravel::{container::Inject, routing::Router};
use serde::Deserialize;

use super::settled;
use crate::api::transaction;
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{self, instances as idb},
    operations::{self, transfer},
};

pub fn routes(route: &mut Router) {
    route.post("/instances/{instance}/transfer", start);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    node: String,
}

/// The node must be an active app-dev node (Orbit's `instance.node_not_app_dev`) and online.
async fn app_dev(state: &AppState, name: &str, side: &str) -> ApiResult<()> {
    let node = db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::validation("node", format!("node {name} not found")))?;
    if !node
        .roles
        .iter()
        .any(|r| r.role == "app-dev" && r.status == "active")
    {
        return Err(ApiError::conflict(
            "instance.node_not_app_dev",
            format!("The {side} Node has no active app-dev role."),
        ));
    }
    crate::api::require_online_at_request(state, &node, || {
        ApiError::conflict(
            "instance.node_inactive",
            format!("The {side} Node {name} is offline."),
        )
    })?;
    Ok(())
}

async fn start(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let (plan, op, claim) = transaction(async || {
        let i = settled(&id, "instance.lifecycle_conflict").await?;
        if i.node == body.node {
            return Err(ApiError::conflict(
                "instance.same_node",
                "Transfer requires a distinct destination Node.",
            ));
        }
        app_dev(&state, &i.node, "source").await?;
        app_dev(&state, &body.node, "destination").await?;
        if i.is_default() && idb::copies(i.id).await? > 0 {
            return Err(ApiError::conflict(
                "instance.default_has_copies",
                "copies of a default run on its node and use its seed; destroy them first",
            ));
        }
        // Ported from `php:NativeInstanceTransferIntent.php:50-53`: destination `.env` renders from stored values.
        if i.environment.is_empty() {
            return Err(ApiError::conflict(
                "env.configuration_missing",
                "Import or store environment configuration before a transfer.",
            ));
        }
        // The export moves through each node's own object bucket: both agents must take the bucket's name.
        for node in [&i.node, &body.node] {
            let features = state.features(node);
            if !features.has(orbit_proto::feature::OBJECT_NODE_BUCKETS) {
                return Err(ApiError::conflict(
                    crate::heartbeats::AGENT_OUTDATED,
                    features.outdated(orbit_proto::feature::OBJECT_NODE_BUCKETS),
                ));
            }
        }
        // The destination rewrites the web server's files for its own bridge: its agent must take them.
        let project = db::projects::get_project_by_id(i.project_id)
            .await?
            .ok_or_else(|| {
                ApiError::conflict(
                    "instance.lifecycle_conflict",
                    "The Instance's Project was removed.",
                )
            })?;
        if !operations::instances::web(&i, &project).is_null() {
            let features = state.features(&body.node);
            if !features.has(orbit_proto::feature::TRANSFER_IMPORT_WEB) {
                return Err(ApiError::conflict(
                    crate::heartbeats::AGENT_OUTDATED,
                    features.outdated(orbit_proto::feature::TRANSFER_IMPORT_WEB),
                ));
            }
        }
        operations::attach::for_node(&i, &body.node, &state.domain_suffix)
            .await
            .map_err(operations::attach::NodeRenderError::into_api_error)?;
        let (Some(container), Some(address)) = (i.container.clone(), i.address.clone()) else {
            return Err(ApiError::conflict(
                "instance.lifecycle_conflict",
                "The Instance has no container to transfer.",
            ));
        };
        // The Conn Server moves with the container: a port on the destination, recorded when the records move.
        let conn_from = crate::db::conn::get(i.id).await?.map(|c| c.port);
        let conn_to = match conn_from {
            None => None,
            Some(_) => Some(
                crate::db::conn::free_port(&body.node, state.conn_ports)
                    .await?
                    .ok_or_else(|| {
                        ApiError::conflict(
                            "conn.port_unavailable",
                            format!("node {} has no free Conn Server port", body.node),
                        )
                    })?,
            ),
        };
        let nodes = [i.node.clone(), body.node.clone()];
        let claim = crate::api::routes::claim_publication(&state, &nodes)?;
        for node in &nodes {
            crate::api::routes::ensure_no_running_publication(node).await?;
        }
        let plan = transfer::Plan {
            instance_id: i.id,
            source: i.node.clone(),
            destination: body.node.clone(),
            // The transfer bucket's object name, recorded with the Operation so a resumed job sends the same one.
            transfer: uuid::Uuid::new_v4().simple().to_string(),
            container,
            address,
            conn_from,
            conn_to,
        };
        let op = operations::record(&i.node, transfer::TRANSFER, plan.input()).await?;
        Ok((plan, op, claim))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let res = transfer::transfer(s, plan).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}
