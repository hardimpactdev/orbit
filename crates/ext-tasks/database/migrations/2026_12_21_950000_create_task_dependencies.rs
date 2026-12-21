use laravel::db::Transaction;

/// `task_dependencies`: the top-level tasks a top-level task waits for before it starts (`crate::dependencies`).
/// Additive.
///
/// A row goes with its dependent task. `blocker_id` names any top-level task, in any Project, and has no foreign key on
/// purpose: a blocker deleted with its Project keeps its ID here, so the dependency shows as unresolved and never
/// releases the waiting task silently. `blocker_deleted_at` records, when the blocker's Project is deleted, that the
/// blocker is gone for good: SQLite may give a later task the same ID, and a marked row never resolves to it.
/// `position` keeps the order the caller gave.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_dependencies (
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            blocker_id INTEGER NOT NULL,
            position INTEGER NOT NULL,
            blocker_deleted_at TEXT,
            PRIMARY KEY (task_id, blocker_id)
        )",
        "CREATE INDEX task_dependencies_blocker ON task_dependencies (blocker_id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
