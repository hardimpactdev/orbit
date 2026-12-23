use laravel::db::Transaction;

/// A start lives in the queue until provisioning claims it. Move only backlog requests on
/// upgrade. A todo reservation may already own a copy even when `instance_id` is null.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_start_queue (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            name TEXT NOT NULL UNIQUE,
            start_requested_at TEXT NOT NULL,
            start_policy TEXT,
            waiting_code TEXT,
            waiting_message TEXT,
            waiting_since TEXT,
            queued_at TEXT
        )",
        "CREATE VIEW task_starts AS
         SELECT task_id, name, start_requested_at, start_policy, waiting_code, waiting_message, waiting_since,
                queued_at, instance_id, host, slot_taken_at, 1 AS reserved FROM task_instances
         UNION ALL
         SELECT task_id, name, start_requested_at, start_policy, waiting_code, waiting_message, waiting_since,
                queued_at, NULL, NULL, NULL, 0 FROM task_start_queue",
    ].into_iter().chain(BACKFILL) {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

/// Earlier versions stored draft intent under the reserved name.
pub(crate) const BACKFILL: [&str; 2] = [
        "INSERT INTO task_start_queue
         SELECT task_id, name, start_requested_at, start_policy, waiting_code, waiting_message, waiting_since, queued_at
         FROM task_instances WHERE instance_id IS NULL AND start_requested_at IS NOT NULL
           AND task_id IN (SELECT id FROM tasks WHERE parent_id IS NULL AND status = 'backlog')",
        "DELETE FROM task_instances WHERE task_id IN (SELECT task_id FROM task_start_queue)",
];
