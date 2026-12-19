use laravel::db::Transaction;

/// The structured observation of a Gateway check: the failure class (`check` or `setup`) of a failed check, and the
/// bounded, redacted report of `monorepo/task-check.sh --report` when the node sent one. Additive: an existing check
/// keeps neither.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_checks ADD COLUMN failure TEXT",
        "ALTER TABLE task_checks ADD COLUMN report TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
