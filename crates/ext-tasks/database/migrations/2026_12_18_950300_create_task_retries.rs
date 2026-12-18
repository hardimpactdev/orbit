use laravel::db::Transaction;

/// One row per automatic retry a task waits for, keyed by its kind (`crate::retries::RetryKind`): how many attempts
/// ran, when the next one is due, the last error, the node whose agent's return pulls it forward, and for a start the
/// requested start policy it resumes with. The flag that names the failure stays on the task while it waits. Additive:
/// an existing task waits for none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_retries (
            task_id    INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            kind       TEXT NOT NULL,
            attempts   INTEGER NOT NULL,
            next_at    TEXT NOT NULL,
            last_error TEXT,
            node       TEXT,
            start_policy TEXT,
            PRIMARY KEY (task_id, kind)
        )",
        "CREATE INDEX task_retries_next_at ON task_retries (next_at)",
        "CREATE INDEX task_retries_node ON task_retries (node) WHERE node IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
