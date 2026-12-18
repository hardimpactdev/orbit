//! instance:transfer: moves a development Instance to another app-dev node, or a single-node production Instance to
//! another app-prod node (Orbit's `StartInstanceTransferAction` admission; the move itself is
//! [`crate::operations::transfer`]).

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use laravel::container::Inject;
use serde::Deserialize;

use super::{find, settled};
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
    with_role(state, name, side, "app-dev", "instance.node_not_app_dev").await
}

/// The node must hold `role` actively (else `missing`) and be online (`instance.node_inactive`).
async fn with_role(
    state: &AppState,
    name: &str,
    side: &str,
    role: &str,
    missing: &'static str,
) -> ApiResult<db::Node> {
    let node = db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::validation("node", format!("node {name} not found")))?;
    if !node
        .roles
        .iter()
        .any(|r| r.role == role && r.status == "active")
    {
        return Err(ApiError::conflict(
            missing,
            format!("The {side} Node has no active {role} role."),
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
        // `.env` points at the new node. This holds for development and production Instances alike.
        let i = find(&id).await?;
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
        if i.is_production() {
            let plan = production(&state, &id, &body.node).await?;
            let op = operations::record(&plan.source, transfer::TRANSFER, plan.input()).await?;
            return Ok((plan, op));
        }
        let i = settled(&id, "instance.lifecycle_conflict").await?;
        distinct(&i, &body.node)?;
        guard_private_routes(&i, &body.node).await?;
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
            production: None,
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

fn distinct(i: &idb::Instance, node: &str) -> ApiResult<()> {
    if i.node == node {
        return Err(ApiError::conflict(
            "instance.same_node",
            "Transfer requires a distinct destination Node.",
        ));
    }
    Ok(())
}

/// A private Route moves only between nodes that route privately.
async fn guard_private_routes(i: &idb::Instance, node: &str) -> ApiResult<()> {
    if crate::db::routes::for_instance(i.id)
        .await?
        .iter()
        .any(|route| route.publication == "private" && route.status == "active")
    {
        crate::api::routes::guard_private_routing(&i.node).await?;
        crate::api::routes::guard_private_routing(node).await?;
    }
    Ok(())
}

/// The admission of a single-node production Instance: inside the transaction that records the Operation, so no deploy,
/// rollback, Process or Schedule change starts in between. A production Instance with a `worker_node` is refused until
/// its transfer is built.
async fn production(state: &AppState, id: &str, node: &str) -> ApiResult<transfer::Plan> {
    let i = find(id).await?;
    if i.worker_node.is_some() {
        return Err(ApiError::conflict(
            "instance.transfer_split_unsupported",
            "A production Instance with a separate worker node does not transfer yet.",
        ));
    }
    distinct(&i, node)?;
    let app_prod =
        |name, side| with_role(state, name, side, "app-prod", "instance.host_unavailable");
    app_prod(&i.node, "source").await?;
    let destination = app_prod(node, "destination").await?;
    if db::node_removal::claimed(&destination.name).await? {
        return Err(ApiError::conflict(
            "node.removing",
            format!("node {} is being removed", destination.name),
        ));
    }
    // A node holds at most one production Instance of a Project.
    if idb::production_on(i.project_id, &destination.name)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict(
            "instance.production_exists",
            format!(
                "Destination Node {} already hosts a production Instance of this Project.",
                destination.name
            ),
        ));
    }
    let (Some(commit), Some(artifact), Some(container), Some(address)) = (
        i.release_live.clone(),
        i.release_artifact.clone(),
        i.container.clone(),
        i.address.clone(),
    ) else {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "The production Instance has no live release to transfer.",
        ));
    };
    if i.status != idb::status::ACTIVE {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    // The import checks readiness on the Routes and a rollback's restore on the source does too.
    if crate::operations::production::release_routes(&i)
        .await
        .is_err()
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "The production Instance has no active Route to serve its release.",
        ));
    }
    // A queued deploy would start on the source while the release moves.
    if crate::operations::instances::busy(i.id, &crate::operations::instances::busy_kinds()).await
        || db::queued_deploy(i.id).await?.is_some()
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            "The Instance is busy with a deploy, rollback, Process, Schedule or another lifecycle operation.",
        ));
    }
    if i.environment.is_empty() {
        return Err(ApiError::conflict(
            "env.configuration_missing",
            "Import or store environment configuration before a transfer.",
        ));
    }
    guard_private_routes(&i, node).await?;
    operations::attach::for_node(&i, node, &state.domain_suffix)
        .await
        .map_err(operations::attach::NodeRenderError::into_api_error)?;
    Ok(transfer::Plan {
        instance_id: i.id,
        source: i.node.clone(),
        destination: node.to_owned(),
        transfer: uuid::Uuid::new_v4().simple().to_string(),
        container,
        address,
        conn_from: None,
        conn_to: None,
        production: Some(transfer::Production { commit, artifact }),
    })
}
