use laravel::db::Transaction;

/// What the Hub needs to know a node's report that comes again, over NATS or the message bus and also after a restart of the Hub:
///
/// - `operation_progress.orders`: the orders that reported a phase of an Operation, a JSON list with the newest last
///   (`operations::progress`). A late repeat says which order it is of, and so whether the phase went on since.
/// - `conn_observations_taken`: the Conn observations that every extension took (`conn_relay`), each by a digest. They stay as
///   long as their Instance: an agent that starts anew tells every thread it follows again, however old.
///
/// Additive only: a phase from before has no orders, and a Hub rolled back to the previous release ignores both.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE operation_progress ADD COLUMN orders TEXT",
        "CREATE TABLE conn_observations_taken (
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            node TEXT NOT NULL,
            digest TEXT NOT NULL,
            taken_at TEXT NOT NULL,
            PRIMARY KEY (instance_id, node, digest)
        )",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
