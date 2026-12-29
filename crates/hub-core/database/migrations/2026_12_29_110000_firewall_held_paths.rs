use laravel::db::Transaction;

/// The paths that running Operations opened before they use them (`db::held_paths`). `consumer_node` NULL is everyone in the
/// zone.
///
/// Additive only: a Hub rolled back to the previous release ignores the table. When that release ends an Operation, its paths
/// go with the next start of a release that knows them (`db::held_paths::end_left`).
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE firewall_held_paths (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
            consumer_node TEXT REFERENCES nodes (id) ON DELETE CASCADE,
            service TEXT NOT NULL,
            zone TEXT NOT NULL,
            port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
            protocol TEXT NOT NULL,
            path TEXT NOT NULL
        )",
        "CREATE INDEX firewall_held_paths_operation ON firewall_held_paths (operation_id)",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
