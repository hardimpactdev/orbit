use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_feedback_fixups (
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            source TEXT NOT NULL,
            subtask_id INTEGER NOT NULL UNIQUE REFERENCES tasks (id) ON DELETE CASCADE,
            PRIMARY KEY (task_id, source)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
