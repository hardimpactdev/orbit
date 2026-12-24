use laravel::db::Transaction;

/// Durable observations of GitHub Actions jobs (`ci.actions_observe`): one health record per
/// source repository, one record per run attempt and one per job of that attempt.
///
/// Additive only: no existing table changes, so a Hub rolled back to the previous release leaves
/// these tables unused. Rows are keyed by GitHub's numeric IDs, never by names, and hold only
/// allowlisted facts: no logs, step output, tokens or raw payloads.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE ci_actions_sources (
            repository_id INTEGER PRIMARY KEY,
            installation_id INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('current', 'unknown', 'rate_limited')),
            retry_after TEXT,
            last_reconciled_at TEXT,
            discovery_since TEXT,
            discovery_page INTEGER CHECK (discovery_page IS NULL OR discovery_page >= 1),
            updated_at TEXT NOT NULL
        )",
        "CREATE TABLE ci_actions_attempts (
            repository_id INTEGER NOT NULL
                REFERENCES ci_actions_sources (repository_id) ON DELETE CASCADE,
            run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL CHECK (run_attempt >= 1),
            workflow TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            event TEXT NOT NULL,
            pull_request INTEGER,
            status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'completed')),
            completed_at TEXT,
            read_at TEXT NOT NULL,
            PRIMARY KEY (repository_id, run_id, run_attempt),
            CHECK ((status = 'completed') = (completed_at IS NOT NULL))
        )",
        "CREATE INDEX ci_actions_attempts_head
         ON ci_actions_attempts (repository_id, head_sha)",
        "CREATE INDEX ci_actions_attempts_pull_request
         ON ci_actions_attempts (repository_id, pull_request)
         WHERE pull_request IS NOT NULL",
        "CREATE INDEX ci_actions_attempts_active
         ON ci_actions_attempts (repository_id, status)
         WHERE status != 'completed'",
        "CREATE INDEX ci_actions_attempts_finished
         ON ci_actions_attempts (completed_at)
         WHERE status = 'completed'",
        "CREATE TABLE ci_actions_jobs (
            repository_id INTEGER NOT NULL,
            run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL,
            job_id INTEGER NOT NULL CHECK (job_id >= 1),
            labels TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'completed')),
            created_at TEXT NOT NULL,
            started_at TEXT,
            completed_at TEXT,
            runner_id INTEGER,
            runner_name TEXT,
            conclusion TEXT,
            read_at TEXT NOT NULL,
            PRIMARY KEY (repository_id, run_id, run_attempt, job_id),
            FOREIGN KEY (repository_id, run_id, run_attempt)
                REFERENCES ci_actions_attempts (repository_id, run_id, run_attempt) ON DELETE CASCADE
        )",
        "CREATE INDEX ci_actions_jobs_active
         ON ci_actions_jobs (repository_id, status)
         WHERE status != 'completed'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
