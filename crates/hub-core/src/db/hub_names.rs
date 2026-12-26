//! The Hub's own names in its database. Until `2026_12_26_120000_hub_release_names` its release records, the kind and
//! idempotency keys of its release Operations and its audit commands were named after the Gateway.
//!
//! Every database runs the same migrations up to that one, so a fresh and an upgraded one end with the same schema.

use laravel::db::Transaction;

use super::{Result, hub_rename};

/// The tables, index, columns and trigger under their present names.
const SCHEMA: [&str; 11] = [
    "ALTER TABLE gateway_releases RENAME TO hub_releases",
    "DROP INDEX gateway_release_active",
    "CREATE UNIQUE INDEX hub_release_active ON hub_releases (1) WHERE outcome IN ('queued', 'running')",
    "ALTER TABLE gateway_release_automation RENAME TO hub_release_automation",
    "ALTER TABLE gateway_fleet_rollout RENAME TO hub_fleet_rollout",
    "ALTER TABLE hub_fleet_rollout RENAME COLUMN last_rolled_out_gateway_sha TO last_rolled_out_hub_sha",
    "ALTER TABLE github_app_registration RENAME COLUMN gateway_url TO hub_url",
    "ALTER TABLE ci_scaleset_proofs RENAME COLUMN technician_cleanup_verified TO agent_cleanup_verified",
    "ALTER TABLE ci_scaleset_macos_assignments RENAME COLUMN technician_cleanup_verified TO agent_cleanup_verified",
    "DROP TRIGGER operations_insert_hub_rename",
    hub_rename::OPERATIONS_TRIGGER,
];

/// The stored values under their present names. A key an earlier Hub used again is the newer of the two.
const VALUES: [&str; 4] = [
    "UPDATE operations SET kind = 'hub.release' WHERE kind = 'gateway.release'",
    "UPDATE OR REPLACE operation_idempotency_keys SET scope = 'hub' || substr(scope, 8)
     WHERE scope IN ('gateway.release', 'gateway.release-automation.fleet-retry')",
    "UPDATE OR REPLACE operation_idempotency_keys SET caller = 'hub' WHERE caller = 'gateway'",
    "UPDATE activities SET command = 'hub:' || substr(command, 9) WHERE command GLOB 'gateway:*'",
];

/// What an earlier Hub recorded in the tables it made for itself. It could not resume the release that was open when it
/// took over and ended that Operation, so the release ends with it: an open one would refuse every later release. Its
/// automation settings count only once it changed them.
const TAKE_BACK: [&str; 5] = [
    "UPDATE hub_releases SET outcome = 'failed', error_code = o.error_code, message = o.error,
        updated_at = COALESCE(o.finished_at, hub_releases.updated_at)
     FROM operations o
     WHERE o.id = hub_releases.operation_id AND o.status NOT IN ('queued', 'running')
       AND hub_releases.outcome IN ('queued', 'running')",
    "INSERT INTO hub_releases (operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code,
        message, created_at, updated_at)
     SELECT operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code,
        message, created_at, updated_at FROM gateway_releases ORDER BY id",
    "DROP TABLE gateway_releases",
    "INSERT OR REPLACE INTO hub_release_automation (id, enabled, revision, pause, last_tick, branch_head)
     SELECT id, enabled, revision, pause, last_tick, branch_head FROM gateway_release_automation WHERE revision > 0",
    "DROP TABLE gateway_release_automation",
];

/// The fleet rollout, which only a restored database holds under both names.
const TAKE_BACK_ROLLOUT: [&str; 2] = [
    "INSERT OR REPLACE INTO hub_fleet_rollout (id, last_rolled_out_hub_sha, last_rolled_out_agent_sha, latest)
     SELECT id, last_rolled_out_gateway_sha, last_rolled_out_agent_sha, latest FROM gateway_fleet_rollout",
    "DROP TABLE gateway_fleet_rollout",
];

/// Whether the database `tx` writes holds `table`.
pub(crate) async fn has_table(tx: &mut Transaction<'_>, table: &str) -> Result<bool> {
    Ok(tx
        .query("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1")
        .bind(table)
        .scalar::<i64>()
        .await?
        .is_some())
}

async fn run(tx: &mut Transaction<'_>, statements: &[&'static str]) -> Result<()> {
    for statement in statements {
        tx.query(*statement).statement().await?;
    }
    Ok(())
}

/// The migration: gives everything its present name and keeps every row.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> Result<()> {
    run(tx, &SCHEMA).await?;
    run(tx, &VALUES).await
}

/// At start, on a database that has the present names. A release that switches back, or a rollback that keeps the
/// database, starts an earlier Hub on it. That Hub makes its own empty release tables and records what it does there,
/// so the next Hub that knows the present names takes those records over.
pub(crate) async fn take_back(tx: &mut Transaction<'_>) -> Result<()> {
    if !has_table(tx, "gateway_releases").await? {
        return Ok(());
    }
    run(tx, &TAKE_BACK).await?;
    if has_table(tx, "gateway_fleet_rollout").await? {
        run(tx, &TAKE_BACK_ROLLOUT).await?;
    }
    run(tx, &VALUES).await
}
