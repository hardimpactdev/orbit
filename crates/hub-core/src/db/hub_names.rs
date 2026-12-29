//! The Hub's own names in its database. Until `2026_12_26_120000_hub_release_names` its release records, the kind and
//! idempotency keys of its release Operations and its audit commands had former names.
//!
//! Every database runs the same migrations up to that one, so a fresh and an upgraded one end with the same schema.

use laravel::db::Transaction;

use super::{Result, hub_rename};

/// The last migration that changed how what the Hub reads is recorded, or who its nodes are to it. A Hub binary that does not
/// hold it cannot read this Hub's database, or refuses the nodes that moved to their identities.
pub const MIGRATION: &str = super::node_wire::MIGRATION;

/// The last migration that renamed what the Hub reads (`app::agent_slot_migration`).
pub const AGENT_SLOT: &str = "2026_12_27_130000_scaleset_macos_agent_slot";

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
    hub_rename::FORMER_OPERATIONS_TRIGGER,
];

/// The stored values under their present names.
const VALUES: [&str; 4] = [
    "UPDATE operations SET kind = 'hub.release' WHERE kind = 'gateway.release'",
    "UPDATE operation_idempotency_keys SET scope = 'hub' || substr(scope, 8)
     WHERE scope IN ('gateway.release', 'gateway.release-automation.fleet-retry')",
    "UPDATE operation_idempotency_keys SET caller = 'hub' WHERE caller = 'gateway'",
    "UPDATE activities SET command = 'hub:' || substr(command, 9) WHERE command GLOB 'gateway:*'",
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
