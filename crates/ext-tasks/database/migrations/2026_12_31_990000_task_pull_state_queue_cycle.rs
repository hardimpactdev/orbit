use laravel::db::Transaction;

/// Tracks the queue cycle of each pull request hold and remembers merge groups retired by
/// re-entry so delayed destruction events from an earlier cycle cannot replace a newer one.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_pull_state ADD COLUMN queue_cycle INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE task_pull_state ADD COLUMN retired_groups TEXT NOT NULL DEFAULT '[]'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
