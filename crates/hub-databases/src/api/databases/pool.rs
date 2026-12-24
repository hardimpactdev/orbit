//! Test database pool routes and Operations:
//!
//! - `GET /api/v1/database-connections/{database}/test-pool`: show pool size, free slots, active
//!   leases, and expired leases awaiting cleanup.
//! - `POST /api/v1/database-connections/{database}/test-pool/lease`: atomically lease one clean
//!   worker database (`<test_database>_test_<slot>`) for an Instance's test run (`201 Created`).
//!   Never returns the database password.
//! - `DELETE /api/v1/database-connections/{database}/test-pool/leases/{lease}`: start a resumable
//!   `database.test_pool_release` Operation (`202 Accepted`) that resets the leased test database
//!   on the server via `database.test_clean` and returns the slot to the pool.
//! - `POST /api/v1/database-connections/{database}/test-pool/cleanup`: start a resumable
//!   `database.test_pool_cleanup` Operation (`202 Accepted`) that resets all expired (or with
//!   `force: true`, all) leased test databases on the server and reclaims their slots.

use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    claim_server, db_err, ensure_no_running_server_op, find, kind, load, server_admin, settled,
};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, data},
    db::{
        databases::{self as ddb, Database, LeaseRefused, Server, TestLease},
        instances as idb,
    },
    operations::{self, JobResult, attach},
};

/// Default test database pool worker count (Orbit's `PostgresTestDatabases::DEFAULT_PROCESSES`).
pub const DEFAULT_PROCESSES: i64 = 8;
/// Maximum test database pool worker count (Orbit's `PostgresTestDatabases::MAX_PROCESSES`).
pub const MAX_PROCESSES: i64 = 32;
/// Default lease TTL in seconds.
const DEFAULT_TTL_SECONDS: i64 = 600;
/// Minimum and maximum lease TTL in seconds.
const MIN_TTL_SECONDS: i64 = 10;
const MAX_TTL_SECONDS: i64 = 3600;

/// Checks that `d` is an active SQL connection with a recorded test database pool.
fn require_pool(d: &Database) -> ApiResult<(&str, i64)> {
    if !matches!(d.driver.as_str(), "pgsql" | "mysql") {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Test database pools require a PostgreSQL or MySQL Database server.",
        ));
    }
    if d.status != "active" {
        return Err(ApiError::conflict(
            "database.connection_inactive",
            format!("database {} is {}", d.slug, d.status),
        ));
    }
    match (d.test_database.as_deref(), d.test_processes) {
        (Some(test_db), Some(processes)) if (1..=MAX_PROCESSES).contains(&processes) => {
            Ok((test_db, processes))
        }
        _ => Err(ApiError::conflict(
            "database.test_pool_missing",
            format!("database {} has no test database pool", d.slug),
        )),
    }
}

fn lease_view(
    d: &Database,
    server: &Server,
    lease: &TestLease,
    now: chrono::DateTime<Utc>,
) -> Value {
    let status = if lease.expires_at > now {
        "active"
    } else {
        "expired"
    };
    let host = server.address.as_deref().unwrap_or_default();
    json!({
        "id": lease.id,
        "connection": d.slug,
        "slot": lease.slot,
        "database": lease.database_name,
        "instance_id": lease.instance_id,
        "holder": lease.holder,
        "status": status,
        "leased_at": lease.leased_at,
        "expires_at": lease.expires_at,
        "env": {
            "DB_CONNECTION": d.driver,
            "DB_HOST": host,
            "DB_PORT": server.port.to_string(),
            "DB_DATABASE": lease.database_name,
            "DB_USERNAME": d.username,
        },
    })
}

/// `GET /api/v1/database-connections/{database}/test-pool`
pub(super) async fn show(Path(slug): Path<String>) -> ApiResult {
    let d = find(&slug).await?;
    let (test_db, processes) = require_pool(&d)?;
    let server = ddb::get_server_by_id(d.server_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    let now = Utc::now();
    let leases = ddb::list_test_leases(d.id).await?;
    let active_count = leases.iter().filter(|l| l.expires_at > now).count();
    let expired_count = leases.len() - active_count;
    let free_slots = (processes as usize).saturating_sub(leases.len());
    let lease_views: Vec<Value> = leases
        .iter()
        .map(|l| lease_view(&d, &server, l, now))
        .collect();
    Ok(data(json!({
        "connection": d.slug,
        "driver": d.driver,
        "owner_instance_id": d.owner_instance_id,
        "test_database": test_db,
        "test_processes": processes,
        "databases": ddb::pool_database_names(Some(test_db), Some(processes)),
        "total_slots": processes,
        "free_slots": free_slots,
        "active_leases": active_count,
        "expired_leases": expired_count,
        "leases": lease_views,
    })))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct LeaseBody {
    instance_id: Option<i64>,
    holder: Option<String>,
    ttl_seconds: Option<i64>,
}

/// `POST /api/v1/database-connections/{database}/test-pool/lease`
pub(super) async fn lease(
    Path(slug): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let body: LeaseBody = crate::api::optional_json(&body)?;
    let ttl = body.ttl_seconds.unwrap_or(DEFAULT_TTL_SECONDS);
    if !(MIN_TTL_SECONDS..=MAX_TTL_SECONDS).contains(&ttl) {
        return Err(ApiError::validation(
            "ttl_seconds",
            format!("ttl_seconds must be between {MIN_TTL_SECONDS} and {MAX_TTL_SECONDS}"),
        ));
    }
    let holder = match body.holder {
        Some(h) => {
            if h.is_empty() || h.len() > 128 || h.bytes().any(|b| b.is_ascii_control()) {
                return Err(ApiError::validation(
                    "holder",
                    "holder must be 1 to 128 printable characters",
                ));
            }
            h
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    let d = find(&slug).await?;
    let (test_db, processes) = require_pool(&d)?;
    // A named Instance must exist; the owning Instance counts only while it does.
    let instance = match body.instance_id {
        Some(id) => Some(
            idb::get(id)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?,
        ),
        None => match d.owner_instance_id {
            Some(id) => idb::get(id).await?,
            None => None,
        },
    };
    let instance_id = instance.as_ref().map(|i| i.id);
    let server = ddb::get_server_by_id(d.server_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    let now = Utc::now();
    // The lease's own transaction re-checks the connection, so a destroy admitted after `find` refuses it.
    let leased =
        match ddb::acquire_test_lease(d.id, test_db, processes, instance_id, &holder, ttl, now)
            .await?
        {
            Ok(leased) => leased,
            Err(LeaseRefused::Inactive(status)) => {
                return Err(ApiError::conflict(
                    "database.connection_inactive",
                    format!("database {} is {status}", d.slug),
                ));
            }
            Err(LeaseRefused::Destroying) => {
                return Err(ApiError::conflict(
                    "database.connection_inactive",
                    format!("database {} is being destroyed", d.slug),
                ));
            }
            Err(LeaseRefused::PoolChanged) => {
                return Err(ApiError::conflict(
                    "operation.target_busy",
                    format!("the test database pool of {} changed; retry", d.slug),
                ));
            }
            Err(LeaseRefused::Exhausted) => {
                return Err(ApiError::conflict(
                    "database.test_pool_exhausted",
                    format!(
                        "all {processes} test database slots for {} are leased or awaiting cleanup",
                        d.slug
                    ),
                ));
            }
        };
    let mut view = lease_view(&d, &server, &leased, now);
    // When leased for an Instance, compute the container-reachable host (bridge on same node, else private IP).
    if let Some(inst) = &instance
        && let Some(host) = attach::server_address(
            &inst.node,
            &server.node,
            server.address.as_deref(),
            server.bridge_address.as_deref(),
        )
    {
        view["env"]["DB_HOST"] = json!(host.to_string());
    }
    Ok((StatusCode::CREATED, data(view)).into_response())
}

/// `DELETE /api/v1/database-connections/{database}/test-pool/leases/{lease}`
pub(super) async fn release(
    state: Inject<AppState>,
    Path((slug, lease_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let not_found = || ApiError::not_found(format!("test lease {lease_id} not found"));
    let id: i64 = lease_id.parse().map_err(|_| not_found())?;
    let d = find(&slug).await?;
    require_pool(&d)?;
    let server = settled(&state, &d).await?;
    let (lease, op, claim) = crate::api::transaction(async || {
        let lease = ddb::get_test_lease(d.id, id).await?.ok_or_else(not_found)?;
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        let input = json!({
            "server_id": server.id,
            "slug": d.slug,
            "lease_id": lease.id,
            "slot": lease.slot,
            "database": lease.database_name,
        });
        let op = operations::record(&server.node, kind::TEST_POOL_RELEASE, input).await?;
        Ok((lease, op, claim))
    })
    .await?;
    let node = server.node.clone();
    operations::run_held(&state, op.clone(), claim, {
        let slug = d.slug.clone();
        move |s| async move { release_job(s, node, slug, lease.id, lease.database_name).await }
    });
    Ok(accepted(op))
}

pub(super) async fn release_job(
    state: AppState,
    node: String,
    slug: String,
    lease_id: i64,
    database_name: String,
) -> JobResult {
    let d = load(&slug).await?;
    let (server, address, root_password) = server_admin(d.server_id).await?;
    let params = json!({
        "driver": d.driver,
        "address": address,
        "port": server.port,
        "root_password": root_password.as_str(),
        "primary_database": d.database,
        "owner": d.username,
        "databases": [database_name],
    });
    let out = operations::send_action(&state, &node, action::DATABASE_TEST_CLEAN, params).await?;
    let released = ddb::delete_test_lease(d.id, lease_id)
        .await
        .map_err(db_err)?;
    Ok(json!({
        "connection": d.slug,
        "lease_id": lease_id,
        "released": released,
        "cleaned": out["cleaned"],
    }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CleanupBody {
    #[serde(default)]
    force: bool,
}

/// `POST /api/v1/database-connections/{database}/test-pool/cleanup`
pub(super) async fn cleanup(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let body: CleanupBody = crate::api::optional_json(&body)?;
    let d = find(&slug).await?;
    require_pool(&d)?;
    let server = settled(&state, &d).await?;
    let (lease_ids, databases, op, claim) = crate::api::transaction(async || {
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        let now = Utc::now();
        let targets = if body.force {
            ddb::list_test_leases(d.id).await?
        } else {
            ddb::list_expired_test_leases(d.id, now).await?
        };
        let lease_ids: Vec<i64> = targets.iter().map(|l| l.id).collect();
        let databases: Vec<String> = targets.iter().map(|l| l.database_name.clone()).collect();
        let input = json!({
            "server_id": server.id,
            "slug": d.slug,
            "force": body.force,
            "lease_ids": lease_ids,
            "databases": databases,
        });
        let op = operations::record(&server.node, kind::TEST_POOL_CLEANUP, input).await?;
        Ok((lease_ids, databases, op, claim))
    })
    .await?;
    let node = server.node.clone();
    operations::run_held(&state, op.clone(), claim, {
        let slug = d.slug.clone();
        move |s| async move { cleanup_job(s, node, slug, lease_ids, databases).await }
    });
    Ok(accepted(op))
}

pub(super) async fn cleanup_job(
    state: AppState,
    node: String,
    slug: String,
    lease_ids: Vec<i64>,
    databases: Vec<String>,
) -> JobResult {
    let d = load(&slug).await?;
    if databases.is_empty() {
        let removed = ddb::delete_test_leases(d.id, &lease_ids)
            .await
            .map_err(db_err)?;
        return Ok(json!({
            "connection": d.slug,
            "reclaimed": removed,
            "cleaned": [],
        }));
    }
    let (server, address, root_password) = server_admin(d.server_id).await?;
    let params = json!({
        "driver": d.driver,
        "address": address,
        "port": server.port,
        "root_password": root_password.as_str(),
        "primary_database": d.database,
        "owner": d.username,
        "databases": databases,
    });
    let out = operations::send_action(&state, &node, action::DATABASE_TEST_CLEAN, params).await?;
    let removed = ddb::delete_test_leases(d.id, &lease_ids)
        .await
        .map_err(db_err)?;
    Ok(json!({
        "connection": d.slug,
        "reclaimed": removed,
        "cleaned": out["cleaned"],
    }))
}
