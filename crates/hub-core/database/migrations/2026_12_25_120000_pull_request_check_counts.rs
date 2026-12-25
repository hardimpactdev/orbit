use laravel::db::Transaction;

/// Check counts beside each projected pull request's `checks_state`. An earlier row has none until its next read.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE pull_requests ADD COLUMN checks_passed INTEGER",
        "ALTER TABLE pull_requests ADD COLUMN checks_total INTEGER",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
