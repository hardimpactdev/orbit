use laravel::db::Transaction;

/// Why the requested wake of a task's sleeping Linux task instance waits for its node's `task_slots`, and since when. Set
/// only while `wake_requested_at` is set and the wake was refused its slots; cleared with the wake's admission or its
/// request. A wait keeps its first time however often it is refused again.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN wake_waiting_code TEXT",
        "ALTER TABLE task_instances ADD COLUMN wake_waiting_message TEXT",
        "ALTER TABLE task_instances ADD COLUMN wake_waiting_since TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
