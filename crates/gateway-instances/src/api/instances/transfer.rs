//! instance:transfer: moves a development Instance to another app-dev node (Orbit's `StartInstanceTransferAction`
//! admission; the move itself is [`crate::operations::transfer`]).

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use laravel::container::Inject;
use serde::Deserialize;

use super::settled;
use crate::api::transaction;
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{self, instances as idb},
    operations::{self, transfer},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("instance:transfer", "/instances/{instance}/transfer", start);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    node: String,
}

/// The node must be an active app-dev node (Orbit's `instance.node_not_app_dev`) and online.
async fn app_dev(state: &AppState, name: &str, side: &str) -> ApiResult<db::Node> {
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
    Ok(node)
}

async fn start(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let (plan, op) = transaction(async || {
        // A server this Instance attaches is moving (`database:server:transfer`), which holds the Instance until its
        // `.env` points at the new node.
        let i = super::find(&id).await?;
        if let Some(slug) = crate::db::databases::transferring_servers_of(i.id)
            .await?
            .into_iter()
            .next()
        {
            return Err(ApiError::conflict(
                "database.server_busy",
                format!("database server {slug}, attached to the Instance, is transferring"),
            ));
        }
        let i = settled(&id, "instance.lifecycle_conflict").await?;
        if i.node == body.node {
            return Err(ApiError::conflict(
                "instance.same_node",
                "Transfer requires a distinct destination Node.",
            ));
        }
        if crate::db::routes::for_instance(i.id)
            .await?
            .iter()
            .any(|route| route.publication == "private" && route.status == "active")
        {
            crate::api::routes::guard_private_routing(&i.node).await?;
            crate::api::routes::guard_private_routing(&body.node).await?;
        }
        app_dev(&state, &i.node, "source").await?;
        let destination = app_dev(&state, &body.node, "destination").await?;
        // A restricted Linux task copy only transfers onto a Linux app-dev destination opted in
        // for task Instances with a free slot in `task_slots` (counting both awake task copies and
        // in-flight incoming task transfers).
        if !i.is_default()
            && idb::restricted_guest(i.id).await?
            && idb::vm_template(i.id).await?.is_none()
        {
            if destination.platform != "linux"
                || destination.settings.task_instances != Some(true)
                || destination.settings.task_slots.is_none_or(|s| s < 1)
            {
                return Err(ApiError::conflict(
                    orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE,
                    format!(
                        "Destination Node {} is not opted in to host Linux task Instances.",
                        destination.name
                    ),
                ));
            }
            let cap = destination.settings.task_slots.expect("checked above");
            let occupied = idb::reserved_linux_task_slots(&destination.name).await?;
            if occupied >= usize::from(cap) {
                return Err(ApiError::new(
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
                    format!(
                        "Destination Node {} is at its Linux task slot ceiling ({occupied}/{cap}).",
                        destination.name
                    ),
                ));
            }
        }
        // Also a default a promotion replaced: its copies still start from its seed.
        if !i.is_production() && idb::copies(i.id).await? > 0 {
            return Err(ApiError::conflict(
                "instance.default_has_copies",
                "copies of a default run on its node and use its seed; destroy them first",
            ));
        }
        if crate::db::nested_fleets::instance(i.id).await?.is_some() {
            return Err(ApiError::conflict(
                "instance.nested_fleet_transfer_unsupported",
                "a nested-fleet Instance's inner volume does not travel with its container export",
            ));
        }
        // Ported from `php:NativeInstanceTransferIntent.php:50-53`: destination `.env` renders from stored values.
        if i.environment.is_empty() {
            return Err(ApiError::conflict(
                "env.configuration_missing",
                "Import or store environment configuration before a transfer.",
            ));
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
        // The port is held from admission, so no Conn Server created on the destination meanwhile takes it, and the
        // destination must publish on a private address before anything moves.
        let conn_to = match conn_from {
            None => None,
            Some(_) => {
                crate::api::private_address(&destination)?;
                let port = crate::db::conn::free_port(&body.node, state.conn_ports)
                    .await?
                    .ok_or_else(|| {
                        ApiError::conflict(
                            "conn.port_unavailable",
                            format!("node {} has no free Conn Server port", body.node),
                        )
                    })?;
                if !crate::db::conn::hold_port(i.id, &body.node, port, chrono::Utc::now()).await? {
                    return Err(ApiError::conflict(
                        "conn.port_unavailable",
                        format!("port {port} on {} is taken", body.node),
                    ));
                }
                Some(port)
            }
        };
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
        Ok((plan, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        transfer::transfer(s, plan).await
    });
    Ok(accepted(op))
}
