use laravel::db::Transaction;

/// A requested start, recorded before it asks for its copy, and its wait for the Project's default to refresh its seed.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN start_requested_at TEXT",
        "ALTER TABLE task_instances ADD COLUMN waiting_code TEXT",
        "ALTER TABLE task_instances ADD COLUMN waiting_message TEXT",
        "ALTER TABLE task_instances ADD COLUMN waiting_since TEXT",
        "ALTER TABLE task_instances ADD COLUMN start_policy TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
