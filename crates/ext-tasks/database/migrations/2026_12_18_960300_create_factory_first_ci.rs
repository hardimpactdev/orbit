use laravel::db::Transaction;

/// The first conclusive CI result on a task's pull request: `passed` once every check on its head settled green, or
/// `failed` at its first red check. Only the first is kept, so a later fix-up push or the expiry of recorded CI jobs
/// never changes it.
///
/// `factory_pull_state.open` is whether the pull request was open when it was last read. A pull request closed unmerged
/// keeps its recorded red check, which vetoes it again if it reopens on the same head, but is no open work.
///
/// Legacy and read-only: Tasks copied these rows into `task_first_ci and task_pull_state.open` at the switchover and owns them since. Nothing writes
/// here; the columns and tables stay for a rollback until a later migration drops them.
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
    tx.query("ALTER TABLE factory_pull_state ADD COLUMN open INTEGER NOT NULL DEFAULT 1")
        .statement()
        .await?;
    Ok(())
}
