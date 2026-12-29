use laravel::db::Transaction;

/// - `firewall_held_paths`: the paths that running Operations opened before they use them (`db::held_paths`). `consumer_node`
///   NULL is everyone in the zone.
/// - `nodes.firewall_recorded`: the digests of the last numbered snapshot without those paths (`db::firewall::Recorded`), after
///   the revision they are of, so a number that an earlier release gave since has none. A restore tells from it that a node is
///   ahead of a backup by nothing but such paths.
/// - `nodes.firewall_ahead`: after a restore, the higher number that the stopped Hub gave the node (`db::firewall::Ahead`), until
///   the next start decides about it.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it. When that release ends an Operation, its paths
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
        "ALTER TABLE nodes ADD COLUMN firewall_recorded TEXT",
        "ALTER TABLE nodes ADD COLUMN firewall_ahead TEXT",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
