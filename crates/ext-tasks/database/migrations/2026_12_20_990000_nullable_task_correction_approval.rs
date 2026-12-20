use laravel::db::Transaction;

/// `task:request-changes` binds a round to the open pull request's `head_sha`, which the round keeps as its
/// `prior_candidate_commit`, so a new round names no approval. Forward only: `task_corrections` is rebuilt with a nullable
/// `review_approval_id`, every recorded round is copied as it was, and both `UNIQUE` keys stay.
pub(crate) const STATEMENTS: [&str; 4] = [
    "CREATE TABLE task_corrections_next (
        id                     INTEGER PRIMARY KEY,
        task_id                INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        round                  INTEGER NOT NULL,
        request_id             TEXT NOT NULL,
        review_approval_id     TEXT,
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
    "INSERT INTO task_corrections_next (id, task_id, round, request_id, review_approval_id, feedback, feedback_sha256,
         prior_candidate_commit, operation_id, prior_reviewer, candidate_commit, approval_id, approved_at, created_at)
     SELECT id, task_id, round, request_id, review_approval_id, feedback, feedback_sha256, prior_candidate_commit,
         operation_id, prior_reviewer, candidate_commit, approval_id, approved_at, created_at
     FROM task_corrections",
    "DROP TABLE task_corrections",
    "ALTER TABLE task_corrections_next RENAME TO task_corrections",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
