use laravel::db::Transaction;

/// What the reads of CI jobs and runners over time need (`ci:jobs`, `insights:ci`, `ci:inventory`): a job's name, what
/// time each source is observed for with the gaps in it, and since when each runner is in its state.
///
/// Additive only: a Hub rolled back to the previous release leaves the new tables and columns unused. Jobs stored before
/// have no name, and the time before the first reconciliation after this one counts as not observed for sure.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE ci_actions_jobs ADD COLUMN name TEXT",
        "CREATE INDEX ci_actions_jobs_created ON ci_actions_jobs (created_at, job_id)",
        "ALTER TABLE ci_actions_sources ADD COLUMN observed_from TEXT",
        "ALTER TABLE ci_actions_sources ADD COLUMN last_refused_at TEXT",
        "CREATE TABLE ci_actions_gaps (
            repository_id INTEGER NOT NULL
                REFERENCES ci_actions_sources (repository_id) ON DELETE CASCADE,
            started_at TEXT NOT NULL,
            ended_at TEXT NOT NULL,
            refusal_code TEXT,
            PRIMARY KEY (repository_id, started_at),
            CHECK (started_at < ended_at)
        ) WITHOUT ROWID",
        "CREATE TABLE ci_runner_listings (
            scope TEXT NOT NULL CHECK (scope IN ('organization', 'repository')),
            target_id INTEGER NOT NULL,
            read_at TEXT NOT NULL,
            PRIMARY KEY (scope, target_id)
        ) WITHOUT ROWID",
        "CREATE TABLE ci_runners (
            scope TEXT NOT NULL,
            target_id INTEGER NOT NULL,
            runner_id INTEGER NOT NULL CHECK (runner_id >= 1),
            name TEXT NOT NULL,
            labels TEXT NOT NULL,
            status TEXT NOT NULL,
            since TEXT NOT NULL,
            gone_at TEXT,
            PRIMARY KEY (scope, target_id, runner_id),
            FOREIGN KEY (scope, target_id)
                REFERENCES ci_runner_listings (scope, target_id) ON DELETE CASCADE
        ) WITHOUT ROWID",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
