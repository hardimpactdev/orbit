//! The Hub's own names in its database. Until `2026_12_26_120000_hub_release_names` its release records, the kind and
//! idempotency keys of its release Operations and its audit commands were named after the Gateway.
//!
//! Every database runs the same migrations up to that one, so a fresh and an upgraded one end with the same schema.

use laravel::db::Transaction;

use super::{Result, hub_rename};

/// The migration's name. A Hub binary that does not hold it cannot find the records it renames.
pub const MIGRATION: &str = "2026_12_26_120000_hub_release_names";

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

/// The stored values under their present names.
const VALUES: [&str; 4] = [
    "UPDATE operations SET kind = 'hub.release' WHERE kind = 'gateway.release'",
    "UPDATE operation_idempotency_keys SET scope = 'hub' || substr(scope, 8)
     WHERE scope IN ('gateway.release', 'gateway.release-automation.fleet-retry')",
    "UPDATE operation_idempotency_keys SET caller = 'hub' WHERE caller = 'gateway'",
    "UPDATE activities SET command = 'hub:' || substr(command, 9) WHERE command GLOB 'gateway:*'",
];

/// Puts back what the migration renamed and keeps every row, also those written since: an earlier Hub reads the result.
/// The audit commands need [`former_commands`] too: the Hub began to write `hub:*` before this migration.
pub const UNDO: [&str; 14] = [
    "DROP TRIGGER operations_insert_hub_rename",
    hub_rename::SCHEMA[4],
    "ALTER TABLE ci_scaleset_macos_assignments RENAME COLUMN agent_cleanup_verified TO technician_cleanup_verified",
    "ALTER TABLE ci_scaleset_proofs RENAME COLUMN agent_cleanup_verified TO technician_cleanup_verified",
    "ALTER TABLE github_app_registration RENAME COLUMN hub_url TO gateway_url",
    "ALTER TABLE hub_fleet_rollout RENAME COLUMN last_rolled_out_hub_sha TO last_rolled_out_gateway_sha",
    "ALTER TABLE hub_fleet_rollout RENAME TO gateway_fleet_rollout",
    "ALTER TABLE hub_release_automation RENAME TO gateway_release_automation",
    "DROP INDEX hub_release_active",
    "ALTER TABLE hub_releases RENAME TO gateway_releases",
    "CREATE UNIQUE INDEX gateway_release_active ON gateway_releases (1)
         WHERE outcome IN ('queued', 'running')",
    "UPDATE operations SET kind = 'gateway.release' WHERE kind = 'hub.release'",
    "UPDATE operation_idempotency_keys SET scope = 'gateway' || substr(scope, 4)
     WHERE scope IN ('hub.release', 'hub.release-automation.fleet-retry')",
    "UPDATE operation_idempotency_keys SET caller = 'gateway' WHERE caller = 'hub'",
];

/// Puts back the audit commands of one of the [`former_commands`].
pub const UNDO_COMMANDS: &str = "UPDATE activities SET command = 'gateway:' || substr(command, 5)
     WHERE id BETWEEN ?1 AND ?2 AND command GLOB 'hub:*'";

/// The activities whose command the migration is about to rename, as ranges of IDs with no `hub:*` command among them.
/// Afterwards nothing tells them from the rows that had that name before.
pub async fn former_commands() -> Result<Vec<(i64, i64)>> {
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    let mut open = false;
    for row in super::sql(
        "SELECT id, command GLOB 'gateway:*' FROM activities
         WHERE command GLOB 'gateway:*' OR command GLOB 'hub:*' ORDER BY id",
    )?
    .select()
    .await?
    {
        let (id, former) = (row.try_get::<i64>(0)?, row.try_get::<bool>(1)?);
        match ranges.last_mut() {
            Some(range) if former && open => range.1 = id,
            _ if former => ranges.push((id, id)),
            _ => {}
        }
        open = former;
    }
    Ok(ranges)
}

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
