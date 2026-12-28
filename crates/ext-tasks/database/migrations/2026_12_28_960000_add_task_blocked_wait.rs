use laravel::db::Transaction;

/// How much of a task's wait in `todo` was spent on blockers. Additive.
///
/// `blocked_wait_ms` counts the time since `todo_since` with an unresolved blocker, up to `blocked_wait_at`. Both start
/// when a task enters `todo` and are final at its start. A null `blocked_wait_ms` is a wait nothing tracked, such as any
/// that began before these columns; it is never estimated.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE tasks ADD COLUMN blocked_wait_ms INTEGER",
        "ALTER TABLE tasks ADD COLUMN blocked_wait_at TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
