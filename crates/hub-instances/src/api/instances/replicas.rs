//! Hub-owned development replica intent. Eligibility is checked at admission, dispatch,
//! publication and clone time. A replica has no Instance, Route, checkout or Conn record.
use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use laravel::container::Inject;
use orbit_proto::{
    action,
    replica::{Plan, Verified},
};
use serde::Deserialize;
use serde_json::json;
use std::time::Instant;
use uuid::Uuid;

use super::{find, nested_ready, settled_seed};
use crate::{
    AppState,
    api::{self, ApiError, ApiResult, accepted, data},
    db::{
        self,
        instances::{Instance, status},
        replicas as records,
    },
    lan,
    operations::{self, replicas as jobs},
};

pub fn routes(route: &mut api::Api<'_>) {
    route.post(
        "instance:replica:set",
        "/instances/{instance}/replicas",
        set,
    );
    route.get(
        "instance:replica:list",
        "/instances/{instance}/replicas",
        list,
    );
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    destination: String,
    enabled: bool,
}

pub(crate) fn ineligible() -> ApiError {
    ApiError::conflict(
        "instance.replica_ineligible",
        "Replication requires an active development default with a private LAN address and a different managed app-dev Node of the same architecture in its Cluster.",
    )
}

async fn eligible(
    state: &AppState,
    i: &Instance,
    destination: &str,
    generation: Uuid,
) -> ApiResult<(i64, Plan)> {
    let source = db::get_node(&i.node).await?.ok_or_else(ineligible)?;
    let target = db::get_node(destination).await?.ok_or_else(ineligible)?;
    if !i.has_own_seed()
        || source.settings.linux_arch() != target.settings.linux_arch()
        || i.status != status::ACTIVE
        || i.node == destination
        || [&source, &target].iter().any(|n| {
            !n.agent
                || n.platform != "linux"
                || !n
                    .roles
                    .iter()
                    .any(|r| r.role == "app-dev" && r.status == "active")
        })
    {
        return Err(ineligible());
    }
    let cluster = db::clusters::membership(&i.node)
        .await?
        .and_then(|m| m.cluster_id)
        .ok_or_else(ineligible)?;
    if db::clusters::membership(destination)
        .await?
        .and_then(|m| m.cluster_id)
        != Some(cluster)
    {
        return Err(ineligible());
    }
    let source_ip = source
        .lan_ip
        .as_deref()
        .and_then(lan::private_host)
        .ok_or_else(ineligible)?;
    let destination_ip = target
        .lan_ip
        .as_deref()
        .map(|ip| lan::private_host(ip).ok_or_else(ineligible))
        .transpose()?;
    if destination_ip == Some(source_ip) {
        return Err(ineligible());
    }
    let nested = if db::nested_fleets::instance(i.id).await?.is_some() {
        nested_ready(state, &target)?;
        Some(
            db::nested_fleets::get(i.project_id)
                .await?
                .ok_or_else(ineligible)?,
        )
    } else {
        None
    };
    let commit = i.seed_commit.as_deref().ok_or_else(ineligible)?;
    let snapshot = format!("seed-{commit}");
    if i.seed_snapshot.as_ref() != Some(&snapshot) {
        return Err(ineligible());
    }
    Ok((
        cluster,
        Plan {
            generation,
            source: i.node.clone(),
            destination: destination.to_owned(),
            instance_id: i.id as u64,
            snapshot,
            source_ip,
            destination_ip,
            port: crate::split_services::incus_peer_port(&source.settings),
            nested,
        },
    ))
}

pub(crate) async fn current(
    state: &AppState,
    i: &Instance,
    row: &records::Replica,
) -> ApiResult<Plan> {
    let (cluster, plan) = eligible(state, i, &row.destination, row.operation).await?;
    if row.invalid || !row.enabled || row.cluster_id != cluster || row.source != i.node {
        return Err(ineligible());
    }
    if records::revision(i.id).await? != row.revision {
        return Err(ApiError::conflict(
            "instance.replica_stale",
            "The source seed changed.",
        ));
    }
    if i.seed_commit.as_ref() != Some(&row.intended_version) {
        return Err(ineligible());
    }
    Ok(plan)
}

async fn verified(state: &AppState, i: &Instance, row: &records::Replica) -> ApiResult<Verified> {
    let plan = current(state, i, row).await?;
    let v = row
        .verified
        .as_ref()
        .filter(|v| v.generation == row.operation && v.identity.complete(plan.nested.is_some()))
        .ok_or_else(ineligible)?;
    if row.verified_version.as_ref() != i.seed_commit.as_ref()
        || !state.presence.is_online(&row.destination)
        || !db::get_operation(row.operation)
            .await?
            .is_some_and(|op| op.status == db::Status::Succeeded)
    {
        return Err(ineligible());
    }
    Ok(v.clone())
}

pub(crate) async fn ready(
    state: &AppState,
    i: &Instance,
    destination: &str,
) -> ApiResult<Verified> {
    let elsewhere = || {
        ApiError::conflict(
            "instance.default_elsewhere",
            format!(
                "No current verified replica on {destination}. The default runs on {}.",
                i.node
            ),
        )
    };
    let row = records::list(i.id, Some(destination))
        .await?
        .pop()
        .ok_or_else(elsewhere)?;
    verified(state, i, &row).await.map_err(|_| elsewhere())
}

/// Whether the replica on `destination` waits for a newer seed that is on its way: the default's seed changed since the
/// replica's last transfer, which starts another, or a transfer runs now. A transfer of the current seed that ended
/// without a verified replica is not on its way.
pub(crate) async fn refreshing(
    state: &AppState,
    i: &Instance,
    destination: &str,
) -> ApiResult<bool> {
    let Some(row) = records::list(i.id, Some(destination)).await?.pop() else {
        return Ok(false);
    };
    if !row.enabled || row.invalid || row.source != i.node || !state.presence.is_online(destination)
    {
        return Ok(false);
    }
    if records::revision(i.id).await? != row.revision {
        return Ok(true);
    }
    Ok(transfer(i.id, &row)
        .await?
        .is_none_or(|op| op.status.is_open()))
}

async fn list(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult {
    let i = find(&id).await?;
    let mut result = Vec::new();
    for row in records::list(i.id, None).await? {
        let op = db::get_operation(row.operation)
            .await?
            .ok_or_else(ineligible)?;
        let op = if row.enabled && op.input["enabled"] == false {
            records::open_transfer(i.id, &row.destination)
                .await?
                .unwrap_or(op)
        } else {
            op
        };
        let readiness = if !row.enabled {
            "disabled"
        } else if op.status.is_open() {
            "refreshing"
        } else if row.invalid || op.status != db::Status::Succeeded {
            "failed"
        } else if settled_seed(&i).await.is_ok() && verified(&state, &i, &row).await.is_ok() {
            "ready"
        } else {
            "stale"
        };
        let (error_code, error) = if row.invalid && row.enabled {
            (
                Some("instance.replica_invalid".to_owned()),
                Some("The destination could not verify the stored seed during a copy.".to_owned()),
            )
        } else {
            (op.error_code, op.error)
        };
        result.push(json!({"source":row.source,"source_instance_id":i.id,"destination":row.destination,
            "cluster_id":row.cluster_id,"enabled":row.enabled,"intended_version":row.intended_version,
            "verified_version":row.verified_version,"readiness":readiness,"operation_id":op.id,
            "error_code":error_code,"error":error}));
    }
    Ok(data(result))
}

async fn set(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let admission = Instant::now();
    let (op, start) = api::transaction(async || {
        let i = find(&id).await?;
        if db::get_node(&body.destination).await?.is_none() {
            return Err(ApiError::validation("destination", "unknown Node"));
        }
        if !body.enabled {
            let row = records::list(i.id, Some(&body.destination))
                .await?
                .pop()
                .ok_or_else(ineligible)?;
            if !row.enabled
                && let Some(op) = db::get_operation(row.operation).await?
            {
                return Ok((op, false));
            }
            let op = record(&i, &body.destination, false).await?;
            records::disable(i.id, &body.destination, op.id).await?;
            // A start that waits for this node only must hear that it is lost.
            crate::extensions::linux_task_capacity_changed().await?;
            return Ok((op, true));
        }
        let (cluster, _) = eligible(&state, &i, &body.destination, Uuid::nil()).await?;
        settled_seed(&i).await?;
        if let Some(row) = records::list(i.id, Some(&body.destination)).await?.pop()
            && let Some(op) = transfer(i.id, &row).await?
            && (op.status.is_open() || verified(&state, &i, &row).await.is_ok())
        {
            if !row.enabled {
                records::reenable(i.id, &body.destination).await?;
            }
            return Ok((op, false));
        }
        Ok((enable(&i, &body.destination, cluster).await?, true))
    })
    .await?;
    if start && body.enabled {
        jobs::start(&state, op.clone());
    } else if start {
        jobs::finish_disable(&state, op.clone(), admission.elapsed());
    }
    Ok(accepted(op))
}

async fn record(i: &Instance, destination: &str, enabled: bool) -> db::Result<db::Operation> {
    record_input(i, destination, enabled, false).await
}

/// `node_signal`: a Node signal started this refresh, which the input records as `"retry":"node"`.
async fn record_input(
    i: &Instance,
    destination: &str,
    enabled: bool,
    node_signal: bool,
) -> db::Result<db::Operation> {
    let mut input = json!({
        "source_instance_id":i.id,"source":i.node,"destination":destination,"enabled":enabled,
        "intended_version":i.seed_commit,
    });
    if node_signal {
        input["retry"] = json!("node");
    }
    operations::record(destination, action::INSTANCE_REPLICA, input).await
}

async fn enable(i: &Instance, destination: &str, cluster: i64) -> db::Result<db::Operation> {
    enable_input(i, destination, cluster, false).await
}

async fn enable_input(
    i: &Instance,
    destination: &str,
    cluster: i64,
    node_signal: bool,
) -> db::Result<db::Operation> {
    let op = record_input(i, destination, true, node_signal).await?;
    records::enable(i, destination, cluster, op.id).await?;
    Ok(op)
}

/// Whether an active Hub self-update or Node lifecycle/converge Operation on `source` or
/// `destination` should defer an automatic replica refresh so it neither gets killed mid-stream
/// by a Hub restart (`operation.interrupted`) nor triggers `tool.agent_update_busy` on the
/// source node. Deferred refreshes are woken automatically when the blocking Operation finishes.
async fn rollout_blocks_replica(source: &str, destination: &str) -> db::Result<bool> {
    Ok(db::has_running_hub_release().await?
        || db::has_running_node_operation(source).await?
        || db::has_running_node_operation(destination).await?)
}

/// Called after deployment or replica completion releases its locks. Intent is re-read under the
/// write transaction, so an operator disabling a destination always wins over a late wake.
pub fn refresh(state: AppState, id: i64) {
    laravel::task::spawn(async move {
        if let Err(e) = refresh_enabled(&state, id).await {
            tracing::error!(%e,id,"read replica destinations");
        }
    });
}

/// Follow the deployed seed, never a moving branch head. The completion of this
/// deployment rechecks the primary in case another commit arrived meanwhile.
async fn refresh_native(state: &AppState, id: i64) -> db::Result<()> {
    use db::instances as idb;
    use operations::instances as ops;
    let pending = db::transaction(async |_| {
        let Some(source) = idb::get(id).await?.filter(Instance::has_own_seed) else {
            return Ok(None);
        };
        let (primary, build) = if source.is_default() {
            let Some(build) = idb::by_name(source.project_id, idb::ARM_DEFAULT)
                .await?
                .filter(Instance::is_arm_default)
            else {
                return Ok(None);
            };
            (source, build)
        } else {
            let Some(primary) = idb::by_name(source.project_id, idb::DEFAULT).await? else {
                return Ok(None);
            };
            (primary, source)
        };
        let Some(commit) = primary
            .seed_commit
            .as_deref()
            .filter(|c| super::valid_commit(c))
        else {
            return Ok(None);
        };
        if primary.status != status::ACTIVE
            || primary.seed_snapshot.as_deref() != Some(&format!("seed-{commit}"))
            || !super::same_configuration(&primary, &build)
            || super::same_revision(&primary, &build)
            || build.status != status::ACTIVE
            || !state.presence.is_online(&build.node)
            || !db::get_node(&build.node)
                .await?
                .is_some_and(|n| n.is_linux_arm64() && super::is_linux_app_dev(&n))
            || ops::busy(primary.id, &[ops::DEPLOY]).await
            || ops::busy(build.id, &ops::busy_kinds()).await
            || db::has_running_node_operation(&build.node).await?
            || db::has_running_hub_release().await?
        {
            return Ok(None);
        }
        // A failed native deploy needs a manual retry or a new primary commit.
        if db::deployments::for_instance(build.id)
            .await?
            .iter()
            .max_by_key(|d| d.id)
            .is_some_and(|d| {
                d.status == db::deployments::status::FAILED && d.commit.as_deref() == Some(commit)
            })
        {
            return Ok(None);
        }
        if ops::seed_held(state, build.id) {
            ops::record_seed_waiting_deploy(&build, Some(commit), "auto").await?;
            return Ok(None);
        }
        let op = ops::record_deploy(&build, Some(commit), "auto").await?;
        Ok(Some((op, build.id, commit.to_owned())))
    })
    .await?;
    if let Some((op, build, commit)) = pending {
        operations::run(state, op, move |s| {
            ops::deploy(s, build, Some(commit), "auto".into())
        });
    }
    Ok(())
}

pub(super) async fn refresh_enabled(state: &AppState, id: i64) -> db::Result<()> {
    if let Err(e) = refresh_native(state, id).await {
        tracing::error!(%e,id,"refresh native default");
    }
    for row in records::list(id, None)
        .await?
        .into_iter()
        .filter(|r| r.enabled)
    {
        let result = db::transaction(async |_| {
            let Some(i) = db::instances::get(id).await?.filter(Instance::has_own_seed) else {
                return Ok(None);
            };
            let Some(latest) = records::list(id, Some(&row.destination)).await?.pop() else {
                return Ok(None);
            };
            if !latest.enabled
                || latest.source != i.node
                || operations::instances::busy(id, &[operations::instances::DEPLOY]).await
            {
                return Ok(None);
            }
            if let Some(op) = transfer(id, &latest).await?
                && (op.status.is_open() || latest.revision == records::revision(id).await?)
            {
                return Ok(None);
            }
            if rollout_blocks_replica(&i.node, &latest.destination).await? {
                return Ok(None);
            }
            enable(&i, &latest.destination, latest.cluster_id)
                .await
                .map(Some)
        })
        .await;
        match result {
            Ok(Some(op)) => jobs::start(state, op),
            Ok(None) => {}
            Err(e) => tracing::error!(%e,id,destination=row.destination,"start replica refresh"),
        }
    }
    Ok(())
}

/// A disable fences the old transfer even after re-enable. Once it ends, an enabled
/// row with no selected transfer needs a fresh generation, even for the same seed.
async fn transfer(id: i64, row: &records::Replica) -> db::Result<Option<db::Operation>> {
    let op = db::get_operation(row.operation)
        .await?
        .ok_or_else(|| laravel::Error::msg("missing replica Operation"))?;
    if op.input["enabled"] == false {
        return records::open_transfer(id, &row.destination).await;
    }
    Ok(Some(op))
}

/// Error codes of a refresh that failed because a Node was not ready. Such a refresh runs again when either Node comes
/// online or newly reports its settings applied.
const NODE_NOT_READY: &[&str] = &[
    "node.offline",
    "operation.timed_out",
    "operation.interrupted",
    "instance.nested_fleet_unavailable",
];

/// At Hub start: starts a refresh again for every enabled replica whose last refresh ended without verifying the
/// default's current seed, whatever its failure.
pub fn retry_all(state: AppState) {
    laravel::task::spawn(async move {
        if let Err(e) = retry_with(&state, None, true).await {
            tracing::error!(%e, "retry replica refreshes");
        }
    });
}

/// After a Hub release finishes without a Linux fleet handover: wakes enabled replicas that
/// missed a deployment or failed because a Node was not ready, without bypassing the readiness
/// allowlist or repeated-timeout guard reserved for Hub boot.
pub fn retry_deferred_all(state: AppState) {
    laravel::task::spawn(async move {
        if let Err(e) = retry_with(&state, None, false).await {
            tracing::error!(%e, "retry deferred replica refreshes");
        }
    });
}

/// When `node` came online, newly reported its settings applied, or finished a blocking Node
/// Operation: starts a refresh again for each enabled replica with `node` as source or destination
/// whose last refresh failed because a Node was not ready, or that missed a deployment.
pub fn retry_on(state: AppState, node: String) {
    laravel::task::spawn(async move {
        if let Err(e) = retry_with(&state, Some(&node), false).await {
            tracing::error!(%e, node, "retry replica refreshes");
        }
    });
}

#[cfg(test)]
pub(crate) async fn retry(state: &AppState, node: Option<&str>) -> db::Result<()> {
    retry_with(state, node, node.is_none()).await
}

#[cfg(test)]
pub(crate) async fn retry_deferred(state: &AppState) -> db::Result<()> {
    retry_with(state, None, false).await
}

async fn retry_with(state: &AppState, node: Option<&str>, startup: bool) -> db::Result<()> {
    for id in db::instances::arm_builds(node).await? {
        if let Err(e) = refresh_native(state, id).await {
            tracing::error!(%e,id,"resume native default refresh");
        }
    }
    for (id, destination) in records::enabled(node).await? {
        let result = db::transaction(async |_| {
            let Some(i) = db::instances::get(id).await?.filter(Instance::has_own_seed) else {
                return Ok(None);
            };
            let Some(row) = records::list(id, Some(&destination)).await?.pop() else {
                return Ok(None);
            };
            if !row.enabled || row.source != i.node {
                return Ok(None);
            }
            let transfer = transfer(id, &row).await?;
            if transfer.as_ref().is_some_and(|op| op.status.is_open()) {
                return Ok(None);
            }
            // A missed deployment always counts. Otherwise the last refresh is for the current seed: retry only one
            // that did not verify, and outside Hub startup only one that failed because a Node was not ready.
            if let Some(op) = transfer
                && row.revision == records::revision(id).await?
            {
                let unready = op
                    .error_code
                    .as_deref()
                    .is_some_and(|c| NODE_NOT_READY.contains(&c));
                // A transfer that a non-startup signal retried and that timed out again waits for a deployment or
                // Hub start: a flapping Node does not start a full transfer each time it returns.
                let timed_out_again = op.input["retry"] == "node"
                    && op.error_code.as_deref() == Some("operation.timed_out");
                if (op.status == db::Status::Succeeded && !row.invalid)
                    || (!startup && (!unready || timed_out_again))
                {
                    return Ok(None);
                }
            }
            // Wait for the signal instead of recording a refresh that cannot succeed yet, or that
            // would collide with an active Hub self-update or Node converge.
            if !state.presence.is_online(&i.node)
                || !state.presence.is_online(&destination)
                || rollout_blocks_replica(&i.node, &destination).await?
            {
                return Ok(None);
            }
            let cluster = match eligible(state, &i, &destination, Uuid::nil()).await {
                Ok((cluster, _)) => cluster,
                Err(e) => {
                    tracing::info!(
                        id,
                        destination,
                        code = e.code,
                        "replica refresh not retried"
                    );
                    return Ok(None);
                }
            };
            if settled_seed(&i).await.is_err() {
                return Ok(None); // The deployment in flight refreshes it when it succeeds.
            }
            enable_input(&i, &destination, cluster, !startup)
                .await
                .map(Some)
        })
        .await;
        match result {
            Ok(Some(op)) => {
                tracing::info!(id, destination, operation = %op.id, "retrying replica refresh");
                jobs::start(state, op);
            }
            Ok(None) => {}
            Err(e) => tracing::error!(%e, id, destination, "retry replica refresh"),
        }
    }
    Ok(())
}
