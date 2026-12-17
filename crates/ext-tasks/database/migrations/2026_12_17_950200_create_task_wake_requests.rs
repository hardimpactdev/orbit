use laravel::db::Transaction;

/// `task:wake`: the running `tasks.wake` Operation of each task, so an explicit request shares a wake already running,
/// and one row per explicit request, keyed by the caller's `request_id` for the life of the Gateway, with the task
/// instance it named and the Operation it answered, committed before that Operation is dispatched. A `request_id` names
/// one task and one task instance only.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN wake_operation_id TEXT",
        "CREATE TABLE task_wake_requests (
            request_id   TEXT PRIMARY KEY,
            task_id      INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            instance_id  INTEGER NOT NULL,
            operation_id TEXT NOT NULL,
            created_at   TEXT NOT NULL
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
