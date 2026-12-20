use laravel::db::Transaction;

/// The provisioning attempt that owns a task's start. Each attempt (a manual `task:start`, a resumed or queued start,
/// an automatic retry) claims the reservation with a new unique `active_owner` token and advances `attempt_generation`,
/// and every write the attempt makes requires both to still match. A unique token, not the generation alone, fences the
/// attempt: a refused reservation is deleted and made again, which starts its generation over, and an older attempt must
/// never match the new row. Additive: an existing reservation has no owner, and the next attempt claims it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_instances ADD COLUMN active_owner TEXT",
        "ALTER TABLE task_instances ADD COLUMN attempt_generation INTEGER NOT NULL DEFAULT 0",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
