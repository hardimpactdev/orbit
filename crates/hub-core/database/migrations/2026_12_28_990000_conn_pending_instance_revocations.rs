use laravel::db::Transaction;

/// Conn sessions still to revoke on an Instance that was asleep when the node holding them was removed.
/// `conn_held_sessions` goes with its consumer's node, so the subjects move here (`db::conn::defer_instance_revocations`)
/// and wait for the Instance's next wake or transfer. No node is referenced; the Instance takes its rows along.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE conn_pending_instance_revocations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            subject TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL
        )",
        "CREATE INDEX conn_pending_instance_revocations_instance
            ON conn_pending_instance_revocations (instance_id)",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
