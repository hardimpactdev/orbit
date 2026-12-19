use laravel::db::Transaction;

/// What a Backlog draft submitted with `task:create` keeps (`crate::brief::draft`). Additive.
///
/// - `task_provenance`: where a top-level task's brief came from, recorded once when the task is created. `repo` is the
///   Project's repository the submitter named, `base_ref` and `base_commit` the branch and full commit the brief was
///   written against, `excluded_changes` a JSON list of changes the work must not make, and `source_link` a private
///   opaque reference to the source, such as a Conn thread. It is provenance only: nothing checks work out from it.
/// - `task_submissions`: one row per authenticated caller and `submission_id`, with the fingerprint of the normalized
///   request and the task it created, so a retry answers the same task and a reused ID with another request is refused.
///   No request body is kept.
///
/// Both go with their task.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_provenance (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            repo TEXT,
            base_ref TEXT,
            base_commit TEXT CHECK (base_commit IS NULL OR length(base_commit) = 40),
            excluded_changes TEXT NOT NULL DEFAULT '[]',
            source_link TEXT,
            created_at TEXT NOT NULL
        )",
        "CREATE TABLE task_submissions (
            caller TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (caller, submission_id)
        )",
        "CREATE INDEX task_submissions_task ON task_submissions (task_id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
