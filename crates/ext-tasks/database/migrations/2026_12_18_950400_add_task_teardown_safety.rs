use laravel::db::Transaction;

/// The teardown of a task whose task instance slept when `task:cancel`, `task:complete` or the end of a merged pull
/// request asked to remove it: `teardown_end` names the end (`cancel` or `complete`) that waits for the one safety wake,
/// and the wake's end runs it again once the task instance is awake, so its unsaved work can be read first. Each
/// `safety_wake_*_at` records that the one safety wake for that end was spent, so no retry wakes the task instance again.
/// Additive: an existing task waits for no teardown.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN teardown_end TEXT",
        "ALTER TABLE task_instances ADD COLUMN safety_wake_cancel_at TEXT",
        "ALTER TABLE task_instances ADD COLUMN safety_wake_complete_at TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
