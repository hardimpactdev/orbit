//! Durable Hub delivery ledger for automated macOS `.app` bundle deliveries (`macos.app_install`).

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE macos_app_deliveries (
            node_id            TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            app_id             TEXT NOT NULL,
            desired_revision   TEXT NOT NULL,
            installed_revision TEXT,
            previous_revision  TEXT,
            status             TEXT NOT NULL CHECK (status IN ('pending', 'running', 'installed', 'deferred_busy', 'failed')),
            last_operation_id  TEXT,
            last_error         TEXT,
            attempts           INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
            updated_at         TEXT NOT NULL,
            installed_at       TEXT,
            PRIMARY KEY (node_id, app_id)
        )",
        "CREATE INDEX macos_app_deliveries_app_status
            ON macos_app_deliveries (app_id, status)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
