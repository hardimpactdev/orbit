use laravel::db::Transaction;

/// When Orbit first marked a task's pull request ready for review and when it first enqueued it into the merge queue.
/// Existing rows stay null; insights fall back to the final approved review timestamp when these columns are absent.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_publications ADD COLUMN pr_ready_at TEXT")
        .statement()
        .await?;
    tx.query("ALTER TABLE task_publications ADD COLUMN pr_enqueued_at TEXT")
        .statement()
        .await?;
    Ok(())
}
