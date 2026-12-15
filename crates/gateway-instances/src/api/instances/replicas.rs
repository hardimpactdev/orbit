//! Gateway-owned development replica intent. Eligibility is checked at admission, dispatch,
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

fn ineligible() -> ApiError {
    ApiError::conflict(
        "instance.replica_ineligible",
        "Replication requires an active development default with a private LAN address and a different managed app-dev Node in its Cluster.",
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
    if !i.is_default()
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
    if row.invalid
        || !row.enabled
        || row.cluster_id != cluster
        || row.source != i.node
        || i.seed_commit.as_ref() != Some(&row.intended_version)
        || records::revision(i.id).await? != row.revision
    {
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

/// Core's one placement rule for a copy of default `i` on another node: the node holds a current, enabled, verified
/// and ready replica of it in the default's Cluster. While that replica's refresh runs or is queued (the default
/// deployed and its enabled replica has not caught up yet), the copy is refused retryable
/// `409 instance.default_seed_in_flight` (`replica_refreshing`), and the refresh's end sends the copy-admission
/// signal. Any other unusable replica is `409 instance.default_elsewhere` with `details.reason` (`missing`,
/// `disabled`, `cluster`, `invalid`, `offline` or `stale`), which waiting does not fix. It never picks another node.
pub(crate) async fn ready(
    state: &AppState,
    i: &Instance,
    destination: &str,
) -> ApiResult<Verified> {
    let elsewhere = |reason: &str| {
        ApiError::conflict(
            "instance.default_elsewhere",
            format!(
                "No current verified replica on {destination} ({reason}). The default runs on {}.",
                i.node
            ),
        )
        .with_details(json!({"reason": reason, "instance_id": i.id, "destination": destination}))
    };
    let Some(row) = records::list(i.id, Some(destination)).await?.pop() else {
        return Err(elsewhere("missing"));
    };
    if !row.enabled {
        return Err(elsewhere("disabled"));
    }
    let cluster = db::clusters::membership(&i.node)
        .await?
        .and_then(|m| m.cluster_id);
    let member = db::clusters::membership(destination)
        .await?
        .and_then(|m| m.cluster_id);
    if cluster.is_none() || member != cluster || Some(row.cluster_id) != cluster {
        return Err(elsewhere("cluster"));
    }
    if row.invalid {
        return Err(elsewhere("invalid"));
    }
    if !state.presence.is_online(destination) {
        return Err(elsewhere("offline"));
    }
    if row.source == i.node && refreshing(i, &row).await? {
        return Err(ApiError::conflict(
            "instance.default_seed_in_flight",
            format!(
                "The default's replica on {destination} is refreshing; create the copy there when the refresh ends."
            ),
        )
        .with_details(json!({
            "reason": "replica_refreshing",
            "instance_id": i.id,
            "seed_commit": i.seed_commit,
            "destination": destination,
            "operation_id": row.operation,
        })));
    }
    verified(state, i, &row)
        .await
        .map_err(|_| elsewhere("stale"))
}

/// Whether the enabled replica's refresh runs, or is queued: its last refresh succeeded but the default has since
/// retaken its seed, and the deploy that retook it starts the refresh once it commits. A failed refresh is not
/// refreshing: it stays stale until someone enables the destination again.
async fn refreshing(i: &Instance, row: &records::Replica) -> ApiResult<bool> {
    let Some(op) = db::get_operation(row.operation).await? else {
        return Ok(false);
    };
    if op.status.is_open() {
        return Ok(true);
    }
    Ok(op.status == db::Status::Succeeded && records::revision(i.id).await? != row.revision)
}

async fn list(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult {
    let i = find(&id).await?;
    let mut result = Vec::new();
    for row in records::list(i.id, None).await? {
        let op = db::get_operation(row.operation)
            .await?
            .ok_or_else(ineligible)?;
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
            "verified_version":row.verified_version,"readiness":readiness,"operation_id":row.operation,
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
            return Ok((op, true));
        }
        let (cluster, _) = eligible(&state, &i, &body.destination, Uuid::nil()).await?;
        settled_seed(&i).await?;
        if let Some(row) = records::list(i.id, Some(&body.destination)).await?.pop()
            && current(&state, &i, &row).await.is_ok()
            && let Some(op) = db::get_operation(row.operation).await?
            && (op.status.is_open() || verified(&state, &i, &row).await.is_ok())
        {
            return Ok((op, false));
        }
        Ok((enable(&i, &body.destination, cluster).await?, true))
    })
    .await?;
    if start {
        jobs::start(&state, op.clone());
    }
    Ok(accepted(op))
}

async fn record(i: &Instance, destination: &str, enabled: bool) -> db::Result<db::Operation> {
    operations::record(
        destination,
        action::INSTANCE_REPLICA,
        json!({
            "source_instance_id":i.id,"source":i.node,"destination":destination,"enabled":enabled,
            "intended_version":i.seed_commit,
        }),
    )
    .await
}

async fn enable(i: &Instance, destination: &str, cluster: i64) -> db::Result<db::Operation> {
    let op = record(i, destination, true).await?;
    records::enable(i, destination, cluster, op.id).await?;
    Ok(op)
}

/// Called only after the deploy commits and releases its locks. Intent is re-read under the
/// write transaction, so an operator disabling a destination always wins over a late wake.
pub fn refresh(state: AppState, id: i64) {
    laravel::task::spawn(async move {
        if let Err(e) = refresh_enabled(&state, id).await {
            tracing::error!(%e,id,"read replica destinations");
        }
    });
}

async fn refresh_enabled(state: &AppState, id: i64) -> db::Result<()> {
    for row in records::list(id, None)
        .await?
        .into_iter()
        .filter(|r| r.enabled)
    {
        let result = db::transaction(async |_| {
            let Some(i) = db::instances::get(id).await?.filter(Instance::is_default) else {
                return Ok(None);
            };
            let Some(latest) = records::list(id, Some(&row.destination)).await?.pop() else {
                return Ok(None);
            };
            if !latest.enabled
                || latest.source != i.node
                || latest.revision == records::revision(id).await?
            {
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
