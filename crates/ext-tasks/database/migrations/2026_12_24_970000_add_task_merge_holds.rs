use laravel::db::Transaction;

/// What a task's `problem` needs to know about its pull request beyond the last merge refusal: when and for which
/// published commit the refusal was recorded, and the hold only a person can end, such as a conflict whose repair was
/// refused, with its commit and time. A refusal from before keeps its last change as its time and has no commit until
/// the next reconciliation records it again.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE tasks ADD COLUMN admission_refused_at TEXT",
        "ALTER TABLE tasks ADD COLUMN admission_refused_head TEXT",
        "ALTER TABLE tasks ADD COLUMN merge_hold TEXT",
        "ALTER TABLE tasks ADD COLUMN merge_hold_at TEXT",
        "ALTER TABLE tasks ADD COLUMN merge_hold_head TEXT",
        "UPDATE tasks SET admission_refused_at = updated_at WHERE admission_refusal IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
