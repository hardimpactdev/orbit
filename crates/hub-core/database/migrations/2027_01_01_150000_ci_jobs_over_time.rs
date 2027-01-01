use std::collections::BTreeMap;

use laravel::db::Transaction;

use crate::db::{actions::decode_ran, job_reruns};

/// What the reads of CI jobs and runners over time need (`ci:jobs`, `insights:ci`, `ci:inventory`): a job's name and whether a
/// later attempt ran it again, what time each source is observed for with the gaps in it, and since when each runner is in its
/// state.
///
/// Additive only: a Hub rolled back to the previous release leaves the new tables and columns unused. Jobs stored before
/// have no name, and the time before the first reconciliation after this one counts as not observed for sure.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE ci_actions_jobs ADD COLUMN name TEXT",
        "ALTER TABLE ci_actions_jobs ADD COLUMN replaced INTEGER NOT NULL DEFAULT 0 CHECK (replaced IN (0, 1))",
        "CREATE INDEX ci_actions_jobs_created ON ci_actions_jobs (created_at, job_id)",
        "ALTER TABLE ci_actions_sources ADD COLUMN observed_from TEXT",
        "ALTER TABLE ci_actions_sources ADD COLUMN last_refused_at TEXT",
        "UPDATE ci_actions_sources SET last_refused_at = updated_at
         WHERE state != 'current' AND last_refusal_code IS NOT NULL",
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
    mark_replaced(tx).await
}

/// Marks the jobs already stored that a later attempt ran again. Only a run with several attempts has any.
async fn mark_replaced(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let rows = tx
        .query(
            "SELECT j.run_attempt, j.job_id, j.name, j.conclusion, j.runner_id, j.started_at, j.completed_at,
                a.status = 'completed', j.repository_id, j.run_id
             FROM ci_actions_jobs j
             JOIN ci_actions_attempts a ON a.repository_id = j.repository_id AND a.run_id = j.run_id
                AND a.run_attempt = j.run_attempt
             WHERE (j.repository_id, j.run_id) IN (
                SELECT repository_id, run_id FROM ci_actions_attempts WHERE run_attempt > 1)",
        )
        .select()
        .await?;
    let mut runs: BTreeMap<(i64, i64), Vec<job_reruns::Ran>> = BTreeMap::new();
    for row in &rows {
        let run = (row.try_get(8)?, row.try_get(9)?);
        runs.entry(run).or_default().push(decode_ran(row)?);
    }
    for ((repository_id, run_id), jobs) in runs {
        for (attempt, job_id) in job_reruns::replaced(&jobs) {
            tx.query(
                "UPDATE ci_actions_jobs SET replaced = 1
                 WHERE repository_id = ?1 AND run_id = ?2 AND run_attempt = ?3 AND job_id = ?4",
            )
            .bind(repository_id)
            .bind(run_id)
            .bind(attempt)
            .bind(job_id)
            .update()
            .await?;
        }
    }
    Ok(())
}
