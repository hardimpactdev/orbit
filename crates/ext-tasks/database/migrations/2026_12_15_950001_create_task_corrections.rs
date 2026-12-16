use laravel::db::Transaction;

/// `task:request-changes`: one row per correction round of a top-level task, keyed by the caller's `request_id`, with the
/// approval it revoked, the exact feedback, the prior candidate and, once approved, the new candidate and approval.
/// `release_started_at` marks a task whose approved commit Orbit began to publish, even when no pull request was
/// recorded. A held approval recorded before approvals had identifiers gets one, so its read can offer the correction.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_corrections (
            id                     INTEGER PRIMARY KEY,
            task_id                INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            round                  INTEGER NOT NULL,
            request_id             TEXT NOT NULL,
            review_approval_id     TEXT NOT NULL,
            feedback               TEXT NOT NULL,
            feedback_sha256        TEXT NOT NULL,
            prior_candidate_commit TEXT NOT NULL,
            operation_id           TEXT NOT NULL,
            prior_reviewer         TEXT,
            candidate_commit       TEXT,
            approval_id            TEXT,
            approved_at            TEXT,
            created_at             TEXT NOT NULL,
            UNIQUE (task_id, request_id),
            UNIQUE (task_id, round)
        )",
        "ALTER TABLE tasks ADD COLUMN release_started_at TEXT",
        "UPDATE task_workflows
         SET state = json_set(state, '$.review_approval_id', lower(hex(randomblob(16))))
         WHERE json_type(state, '$.step.Approved') = 'text'
           AND json_type(state, '$.review_approval_id') IS NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
