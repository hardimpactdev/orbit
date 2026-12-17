use laravel::db::Transaction;

/// Durable atomic leases for dynamic self-hosted CI runner overflow (`ci:runner-lease`).
///
/// Additive only: no existing table changes, so a Hub rolled back to the previous release leaves
/// this table unused. Keyed by GitHub's immutable repository ID, runner pool, run ID, run attempt,
/// and planned job key so retries for the same workflow attempt are idempotent.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE ci_runner_leases (
            repository_id INTEGER NOT NULL,
            pool TEXT NOT NULL,
            run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL CHECK (run_attempt >= 1),
            job_key TEXT NOT NULL,
            runner TEXT NOT NULL,
            leased_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            released_at TEXT,
            PRIMARY KEY (repository_id, pool, run_id, run_attempt, job_key)
        )",
        "CREATE INDEX ci_runner_leases_active
         ON ci_runner_leases (repository_id, pool, expires_at)
         WHERE released_at IS NULL",
        "CREATE INDEX ci_runner_leases_released
         ON ci_runner_leases (released_at)
         WHERE released_at IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
