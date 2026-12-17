use laravel::db::Transaction;

/// When a step of the task asked for its sleeping task instance to be woken and now waits for that wake. The wake runs
/// as its own Operation without the task lock; its end takes the lock again, clears this and resumes the step.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_instances ADD COLUMN wake_requested_at TEXT")
        .statement()
        .await?;
    Ok(())
}
