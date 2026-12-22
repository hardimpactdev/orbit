use laravel::db::Transaction;

/// Preserve legacy hints and live VM placements. Only waiting starts lose their host.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE pooled_runners (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            node TEXT,
            vm_template TEXT NOT NULL
        )",
        "INSERT INTO pooled_runners SELECT project_id, node, vm_template FROM task_project_runners",
        "DROP TABLE task_project_runners",
        "ALTER TABLE pooled_runners RENAME TO task_project_runners",
        "UPDATE task_instances SET host = NULL WHERE slot_taken_at IS NULL AND queued_at IS NOT NULL AND host IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
