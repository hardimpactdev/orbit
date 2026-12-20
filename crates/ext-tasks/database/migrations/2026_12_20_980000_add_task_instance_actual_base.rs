use laravel::db::Transaction;

/// What the task's copy actually started from, recorded by the start attempt that owns it before the first turn: the
/// commit its checkout started at and, for a macOS VM, the `VMPal` template it was cloned from. Additive: a task bound
/// before the recheck has neither.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN actual_base_commit TEXT",
        "ALTER TABLE task_instances ADD COLUMN actual_vm_template TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
