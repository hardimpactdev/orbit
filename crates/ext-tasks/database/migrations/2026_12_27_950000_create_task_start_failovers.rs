use laravel::db::Transaction;

/// `task_start_failovers`: the one move of a Linux start off the node its copy failed on (`crate::failover`). Additive:
/// a start requested before this table has no row and has not moved.
///
/// `node`, `operation_id` and `cause` name the confirmed failure. `rolled_back_at` is set once core removed that copy,
/// in the transaction that queues the start again, and excludes `node` from its placement. `claimed_at` is set in
/// the transaction that admits the start's one other copy, and never cleared while the request lasts.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_start_failovers (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            node TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            cause TEXT NOT NULL,
            failed_at TEXT NOT NULL,
            rolled_back_at TEXT,
            claimed_at TEXT CHECK (claimed_at IS NULL OR rolled_back_at IS NOT NULL)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
