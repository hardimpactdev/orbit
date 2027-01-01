use laravel::db::Transaction;

/// Tracks the queue cycle, active merge group, GitHub merge-group timestamps, and retired groups of
/// each pull request hold so delayed destruction events from an earlier cycle cannot replace or
/// block a newer cycle's eviction group.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_pull_state ADD COLUMN queue_cycle INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE task_pull_state ADD COLUMN retired_groups TEXT NOT NULL DEFAULT '[]'",
        "ALTER TABLE task_pull_state ADD COLUMN active_group_sha TEXT",
        "ALTER TABLE task_pull_state ADD COLUMN active_group_at TEXT",
        "ALTER TABLE task_pull_state ADD COLUMN dequeued_group_at TEXT",
        "ALTER TABLE task_pull_state ADD COLUMN prior_group_at TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
