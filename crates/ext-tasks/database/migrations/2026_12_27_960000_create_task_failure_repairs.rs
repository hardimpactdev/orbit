use laravel::db::Transaction;

/// The one repair task of a CI failure that came back on a pull request that did not cause it (`pulls/ownership.rs`),
/// and the task pull requests that wait for it. `task_ci_retries` stays what holds a pull request: a row here says who
/// repairs the failure and what may end the hold.
///
/// `task_failure_repairs` has one `open` row per Project and failure:
///
/// - `open`: `task_id` repairs it. A task that ended or is gone (null) without landing keeps the row open until a
///   replacement takes it.
/// - `landed`: the default branch was seen to contain `merge_commit_sha`, the repair's merge.
/// - `outside`: an independently reviewed delivery proved a cause outside the repository, kept in `evidence`.
///
/// `adopted` marks a failure that another repair took over from a task that ended, or that nobody repaired: its merge
/// counts only with a review that covered the added objective (`repair-<id>`).
///
/// `base_jobs` are the red jobs of the base branch, as JSON, that showed the failure while the repair was open. A job runs
/// once, so the same evidence never opens another repair of a failure that was proven to come from outside.
///
/// `task_failure_waiters` links each affected task. A link ends (`released_at`) once the task's own published head
/// contains the landed repair. `refreshed_head` is the head Orbit asked GitHub to update from the base branch, so nothing
/// asks twice; without `refreshed_at` that head needs a person.
///
/// `task_ci_retries.outages` are the claimed failures whose own output showed an external service failing, as JSON.
///
/// A hold from before these tables has no link. The next read of its pull request makes one.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_failure_repairs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            signature TEXT NOT NULL,
            task_id INTEGER REFERENCES tasks (id) ON DELETE SET NULL,
            state TEXT NOT NULL CHECK (state IN ('open', 'landed', 'outside')),
            merge_commit_sha TEXT,
            evidence TEXT,
            adopted INTEGER NOT NULL DEFAULT 0,
            base_jobs TEXT NOT NULL DEFAULT '[]',
            created_at TEXT NOT NULL,
            settled_at TEXT
        )",
        "CREATE UNIQUE INDEX task_failure_repairs_open
         ON task_failure_repairs (project_id, signature) WHERE state = 'open'",
        "CREATE INDEX task_failure_repairs_task ON task_failure_repairs (task_id)",
        "CREATE TABLE task_failure_waiters (
            repair_id INTEGER NOT NULL REFERENCES task_failure_repairs (id) ON DELETE CASCADE,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            refreshed_head TEXT,
            refreshed_at TEXT,
            created_at TEXT NOT NULL,
            released_at TEXT,
            PRIMARY KEY (repair_id, task_id)
        )",
        "ALTER TABLE task_ci_retries ADD COLUMN outages TEXT",
        "CREATE INDEX task_failure_waiters_task ON task_failure_waiters (task_id) WHERE released_at IS NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
