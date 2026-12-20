use laravel::db::Transaction;

/// `task_project_reservations`: the one active task of a kind a Project may hold at a time (`crate::reservation`).
/// Additive.
///
/// The primary key `(project_id, kind)` lets the database refuse a second owner, however many batches are accepted at
/// once. `task_id` is the owning task: a release names it, so a late cleanup of an earlier task never clears its
/// successor's row. `batch_id` is the caller's ID of the batch whose acceptance created the task, so a retry of that
/// acceptance answers the same task. A row goes with its task and its Project.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_project_reservations (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('annotator')),
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            batch_id TEXT NOT NULL,
            acquired_at TEXT NOT NULL,
            PRIMARY KEY (project_id, kind)
        )",
        "CREATE INDEX task_project_reservations_task ON task_project_reservations (task_id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
