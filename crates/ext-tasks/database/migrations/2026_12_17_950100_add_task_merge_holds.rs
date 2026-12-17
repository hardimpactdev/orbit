use laravel::db::Transaction;

/// When a task's pull request merged while the task was still at work: the merge does not end it, and only
/// `task:complete` or `task:cancel` does.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tasks ADD COLUMN merge_held_at TEXT")
        .statement()
        .await?;
    Ok(())
}
