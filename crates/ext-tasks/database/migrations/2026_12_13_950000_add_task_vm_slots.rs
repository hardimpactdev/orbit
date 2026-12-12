use laravel::db::Transaction;

/// A macOS runner start's place in its host's VM queue and the slot it holds. `host` is the macOS node the start was
/// admitted or queued against, `queued_at` is its FIFO key (kept when it is requeued), and `slot_taken_at` is set while
/// the task's Instance holds one of the host's slots, from admission until its VM is gone. All are null for Linux runs.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN host TEXT",
        "ALTER TABLE task_instances ADD COLUMN queued_at TEXT",
        "ALTER TABLE task_instances ADD COLUMN slot_taken_at TEXT",
        "CREATE INDEX task_instances_host ON task_instances (host) WHERE host IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
