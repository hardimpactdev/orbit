use laravel::db::Transaction;

/// The first conclusive CI result on a task's pull request: `passed` once every check on its head settled green, or
/// `failed` at its first red check. Only the first is kept, so a later fix-up push or the expiry of recorded CI jobs
/// never changes it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_first_ci (
            task_id INTEGER PRIMARY KEY,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK (outcome IN ('passed', 'failed')),
            first_check TEXT,
            recorded_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    tx.query("CREATE INDEX factory_first_ci_project ON factory_first_ci (project_id, recorded_at)")
        .statement()
        .await?;
    Ok(())
}
