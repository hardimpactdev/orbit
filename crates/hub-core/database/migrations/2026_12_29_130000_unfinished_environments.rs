use laravel::db::Transaction;

/// - `instance_unfinished_environments`: what an attachment may have written into an Instance's `.env` before it failed, for
///   each side of the Instance (`db::held_paths::begin`). It stays until a later change of the same keys succeeds.
///   `database_connection_id` or `websocket_app_id` is what it attaches. Both are NULL for a change of what is attached already.
///   This release destroys neither before the row is gone. The row goes with one that an earlier release destroys.
/// - `firewall_held_paths.unfinished_id`: the unfinished environment that keeps the path. NULL is a path that ends with its
///   Operation.
///
/// Additive only: a Hub rolled back to the previous release ignores both. That release gives no node strict access, so nothing
/// closes when it ends every path of an Operation that ended.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE instance_unfinished_environments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            database_connection_id INTEGER REFERENCES database_connections (id) ON DELETE CASCADE,
            websocket_app_id INTEGER REFERENCES websocket_apps (id) ON DELETE CASCADE,
            written TEXT /* Encrypted<Value> */ NOT NULL,
            created_at TEXT NOT NULL
        )",
        "ALTER TABLE firewall_held_paths ADD COLUMN unfinished_id INTEGER
            REFERENCES instance_unfinished_environments (id) ON DELETE CASCADE",
        "CREATE INDEX firewall_held_paths_unfinished ON firewall_held_paths (unfinished_id)",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
