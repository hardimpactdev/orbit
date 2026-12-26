use laravel::db::Transaction;

/// A start sets no model list and no request cap, so nothing stores one.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "DROP VIEW task_starts",
        "ALTER TABLE task_instances DROP COLUMN start_policy",
        "ALTER TABLE task_instances DROP COLUMN applied_policy",
        "ALTER TABLE task_start_queue DROP COLUMN start_policy",
        "ALTER TABLE task_retries DROP COLUMN start_policy",
        "CREATE VIEW task_starts AS
         SELECT task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since,
                queued_at, instance_id, host, slot_taken_at, 1 AS reserved FROM task_instances
         UNION ALL
         SELECT task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since,
                queued_at, NULL, NULL, NULL, 0 FROM task_start_queue",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
