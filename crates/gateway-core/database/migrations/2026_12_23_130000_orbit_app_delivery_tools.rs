use std::collections::HashSet;

use laravel::db::Transaction;

/// Adds Orbit app delivery bookkeeping columns to `tools` (`previous_version`, `installed_at`,
/// `delivery_attempts`) and idempotently backfills existing `macos_app_deliveries` rows into
/// `tools` with `manager = 'orbit'`.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let existing_columns: HashSet<String> = tx
        .query("PRAGMA table_info(tools)")
        .select()
        .await?
        .into_iter()
        .filter_map(|row| row.try_get::<String>(1).ok())
        .collect();

    for (column, ddl) in [
        (
            "previous_version",
            "ALTER TABLE tools ADD COLUMN previous_version TEXT",
        ),
        (
            "installed_at",
            "ALTER TABLE tools ADD COLUMN installed_at TEXT",
        ),
        (
            "delivery_attempts",
            "ALTER TABLE tools ADD COLUMN delivery_attempts INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !existing_columns.contains(column) {
            tx.query(ddl).statement().await?;
        }
    }

    tx.query(
        "INSERT OR IGNORE INTO tools (
             node, manager, package, display_name, desired_version, status,
             installed_version, previous_version, failed_operation, error_code, owned,
             installed_at, delivery_attempts, created_at, updated_at
         )
         SELECT
             d.node_id,
             'orbit',
             d.app_id,
             CASE d.app_id
                 WHEN 'commander' THEN 'Commander'
                 WHEN 'station' THEN 'Agent Station'
                 WHEN 'orbit' THEN 'Orbit'
                 WHEN 'remote-control' THEN 'Orbit Remote Control'
                 ELSE NULL
             END,
             d.desired_revision,
             CASE d.status
                 WHEN 'installed' THEN 'installed'
                 WHEN 'running' THEN CASE WHEN d.installed_revision IS NULL THEN 'installing' ELSE 'updating' END
                 WHEN 'installing' THEN 'installing'
                 WHEN 'failed' THEN 'failed'
                 ELSE 'pending'
             END,
             d.installed_revision,
             d.previous_revision,
             CASE
                 WHEN d.status = 'failed' THEN CASE WHEN d.installed_revision IS NULL THEN 'install' ELSE 'update' END
                 ELSE NULL
             END,
             CASE WHEN d.status = 'failed' THEN d.last_error ELSE NULL END,
             1,
             d.installed_at,
             d.attempts,
             COALESCE(d.installed_at, d.updated_at),
             d.updated_at
         FROM macos_app_deliveries d
         INNER JOIN nodes n ON n.name = d.node_id
         WHERE d.app_id != 'orbit-agent'",
    )
    .statement()
    .await?;

    Ok(())
}
