use laravel::db::Transaction;

/// A completed attempt's failed job listing (job_id = 0) or one job's complete failure parse.
/// GitHub job IDs are positive. Neither entry contains a log or an artifact.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE github_failure_history (
            repository_id INTEGER NOT NULL,
            run_id INTEGER NOT NULL,
            attempt INTEGER NOT NULL,
            job_id INTEGER NOT NULL,
            parser_version INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            payload TEXT NOT NULL,
            cached_at INTEGER NOT NULL,
            PRIMARY KEY (repository_id, run_id, attempt, job_id, parser_version)
        ) WITHOUT ROWID",
        "CREATE INDEX github_failure_history_age ON github_failure_history(cached_at)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
