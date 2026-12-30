//! instance:transfer: moves a development Instance to another app-dev node, or a production Instance's web release to
//! another app-prod node: a single-node one with its Processes and Schedules, a split one with its `worker_node` kept
//! (Orbit's `StartInstanceTransferAction` admission; the move itself is [`crate::operations::transfer`]).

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
        let source = app_dev(&state, &i.node, "source").await?;
        let destination = app_dev(&state, &body.node, "destination").await?;
        if source.settings.linux_arch() != destination.settings.linux_arch() {
            return Err(ApiError::conflict(
                "instance.placement_conflict",
                "A development container needs a destination with the same CPU architecture.",
            ));
        }
        crate::api::refuse_app_dev_relocation(&destination.name).await?;
        // Also a default a promotion replaced: its copies still start from its seed.
        if !i.is_production() && idb::copies(i.id).await? > 0 {
            return Err(ApiError::conflict(
                "instance.default_has_copies",
                "copies of a default run on its node and use its seed; destroy them first",
            ));
        }
        // It never moves, so a full destination must not tell its caller to try again.
        refuse_nested_fleet(&i).await?;
        if is_task_copy(&i).await? {
            let needed = db::nested_fleets::slot_weight(i.project_id).await?;
            check_task_capacity(&destination, needed).await?;
        }
        check_development(&state, &i, &body.node).await?;
        let plan = development_plan(&state, &i, &destination).await?;
        let op = operations::record(&i.node, transfer::TRANSFER, plan.input()).await?;
        Ok((plan, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        transfer::transfer(s, plan).await
    });
    Ok(accepted(op))
}

/// Whether `i` is a Linux task Instance, the restricted copy of a task or a schedule run: awake, it takes its Project's
/// [weight](db::nested_fleets::slot_weight) in `task_slots` wherever it runs. One that a caller created takes none.
pub async fn is_task_copy(i: &idb::Instance) -> ApiResult<bool> {
    Ok(!i.has_own_seed()
        && idb::guest_owner(i.id)
            .await?
            .is_some_and(idb::RestrictedGuestOwner::is_task)
        && idb::vm_template(i.id).await?.is_none())
}

/// Whether `destination` takes restricted Linux task copies that need `needed` slots together: a Linux app-dev node opted
/// in for task Instances whose `task_slots` hold them beside those taken already (awake task copies, in-flight incoming
/// task transfers and pending wakes).
pub async fn check_task_capacity(destination: &db::Node, needed: usize) -> ApiResult<()> {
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
    super::refuse_full_task_node(destination, needed).await
}

/// Refuses a nested-fleet Instance, whose inner volume does not travel.
pub async fn refuse_nested_fleet(i: &idb::Instance) -> ApiResult<()> {
    if crate::db::nested_fleets::instance(i.id).await?.is_some() {
        return Err(ApiError::conflict(
            "instance.nested_fleet_transfer_unsupported",
            "a nested-fleet Instance's inner volume does not travel with its container export",
        ));
    }
    Ok(())
}

/// What a development Instance needs to travel to `destination`: stored environment configuration that renders for the
/// destination, and a container.
pub async fn check_development(
    state: &AppState,
    i: &idb::Instance,
    destination: &str,
) -> ApiResult<()> {
    // Ported from `php:NativeInstanceTransferIntent.php:50-53`: destination `.env` renders from stored values.
    if i.environment.is_empty() {
        return Err(ApiError::conflict(
            "env.configuration_missing",
            "Import or store environment configuration before a transfer.",
        ));
    }
    operations::attach::for_node(i, destination, &state.domain_suffix)
        .await
        .map_err(operations::attach::NodeRenderError::into_api_error)?;
    if i.container.is_none() || i.address.is_none() {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "The Instance has no container to transfer.",
        ));
    }
    Ok(())
}

/// The plan of a development Instance's move to `destination`, holding its Conn Server port there: from now on, so no
/// Conn Server created on the destination meanwhile takes it. The destination must publish on a private address before
/// anything moves.
pub async fn development_plan(
    state: &AppState,
    i: &idb::Instance,
    destination: &db::Node,
) -> ApiResult<transfer::Plan> {
    let (Some(container), Some(address)) = (i.container.clone(), i.address.clone()) else {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "The Instance has no container to transfer.",
        ));
    };
    let conn_from = crate::db::conn::get(i.id).await?.map(|c| c.port);
    let conn_to = match conn_from {
        None => None,
        Some(_) => {
            super::conn_address(destination)?;
            let node = &destination.name;
            let port = crate::db::conn::free_port(node, state.conn_ports)
                .await?
                .ok_or_else(|| {
                    ApiError::conflict(
                        "conn.port_unavailable",
                        format!("node {node} has no free Conn Server port"),
                    )
                })?;
            if !crate::db::conn::hold_port(i.id, node, port, chrono::Utc::now()).await? {
                return Err(ApiError::conflict(
                    "conn.port_unavailable",
                    format!("port {port} on {node} is taken"),
                ));
            }
            Some(port)
        }
    };
    Ok(transfer::Plan {
        instance_id: i.id,
        source: i.node.clone(),
        destination: destination.name.clone(),
        // The transfer bucket's object name, recorded with the Operation so a resumed job sends the same one.
        transfer: uuid::Uuid::new_v4().simple().to_string(),
        container,
        address,
        conn_from,
        conn_to,
        production: None,
    })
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
pub async fn guard_private_routes(i: &idb::Instance, node: &str) -> ApiResult<()> {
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

/// The admission of a production Instance's transfer request: inside the transaction that records the Operation, so no
/// deploy, rollback, Process, Schedule or environment change starts in between. No production Instance moves onto or off
/// a node, nor onto its worker, while an `app-prod` relocation moves that node's production Instances.
async fn production(state: &AppState, id: &str, node: &str) -> ApiResult<transfer::Plan> {
    let i = find(id).await?;
    for name in [i.node.as_str(), node]
        .into_iter()
        .chain(i.worker_node.as_deref())
    {
        crate::api::refuse_app_prod_relocation(name).await?;
    }
    production_plan(state, &i, node, None).await
}

/// When a production Instance's transfer is checked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    /// Before an `app-prod` relocation prepares its target: the destination exists but need not hold `app-prod` yet.
    Preflight,
    /// Right before the move: the destination holds `app-prod` actively and is online.
    Final,
}

/// What a production Instance needs to move its web release to `node`. A split Instance (with a `worker_node`) moves
/// only its web release: its worker stays, so the destination must not be the worker (no consolidation), and the worker,
/// like both web nodes, must be an available app-prod node that reaches the destination. `holder` is the running
/// Operation that checks, whose own hold on the Instance does not make it busy.
pub async fn check_production(
    state: &AppState,
    i: &idb::Instance,
    node: &str,
    stage: Stage,
    holder: Option<uuid::Uuid>,
) -> ApiResult<()> {
    if i.worker_node.as_deref() == Some(node) {
        return Err(ApiError::conflict(
            "instance.transfer_split_unsupported",
            "The destination is the Instance's worker node: a split production Instance moves only its web release, \
             and never onto its worker node.",
        ));
    }
    distinct(i, node)?;
    let app_prod =
        |name, side| with_role(state, name, side, "app-prod", "instance.host_unavailable");
    app_prod(&i.node, "source").await?;
    let destination = match stage {
        Stage::Final => app_prod(node, "destination").await?,
        Stage::Preflight => db::get_node(node)
            .await?
            .ok_or_else(|| ApiError::validation("node", format!("node {node} not found")))?,
    };
    if let Some(worker) = i.worker_node.as_deref() {
        app_prod(worker, "worker").await?;
    }
    for name in std::iter::once(destination.name.as_str()).chain(i.worker_node.as_deref()) {
        if db::node_removal::claimed(name).await? {
            return Err(ApiError::conflict(
                "node.removing",
                format!("node {name} is being removed"),
            ));
        }
    }
    // The destination web node and the retained worker reach each other: SSR, Nightwatch and the next deploy's push.
    if let Some(worker) = i.worker_node.as_deref() {
        crate::split_services::resolve_split_peers(node, worker)
            .await
            .map_err(|e| {
                ApiError::conflict("deployment.peer_unreachable", e.message().to_owned())
            })?;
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
    if i.release_live.is_none()
        || i.release_artifact.is_none()
        || i.container.is_none()
        || i.address.is_none()
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "The production Instance has no live release to transfer.",
        ));
    }
    if i.status != idb::status::ACTIVE {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    // The import checks readiness on the Routes and a rollback's restore on the source does too.
    if crate::operations::production::release_routes(i)
        .await
        .is_err()
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "The production Instance has no active Route to serve its release.",
        ));
    }
    // A queued deploy would start on the source while the release moves.
    let busy = state
        .locks
        .operation_holding(
            &crate::operations::instances::instance_key(i.id),
            &crate::operations::instances::busy_kinds(),
            holder,
        )
        .is_some();
    if busy || db::queued_deploy(i.id).await?.is_some() {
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
    guard_private_routes(i, node).await?;
    operations::attach::for_node(i, node, &state.domain_suffix)
        .await
        .map_err(operations::attach::NodeRenderError::into_api_error)?;
    Ok(())
}

/// The plan of a production Instance's move to `node`, after its [final](Stage::Final) checks.
pub async fn production_plan(
    state: &AppState,
    i: &idb::Instance,
    node: &str,
    holder: Option<uuid::Uuid>,
) -> ApiResult<transfer::Plan> {
    check_production(state, i, node, Stage::Final, holder).await?;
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
    Ok(transfer::Plan {
        instance_id: i.id,
        source: i.node.clone(),
        destination: node.to_owned(),
        transfer: uuid::Uuid::new_v4().simple().to_string(),
        container,
        address,
        conn_from: None,
        conn_to: None,
        production: Some(transfer::Production {
            commit,
            artifact,
            worker_node: i.worker_node.clone(),
        }),
    })
}
