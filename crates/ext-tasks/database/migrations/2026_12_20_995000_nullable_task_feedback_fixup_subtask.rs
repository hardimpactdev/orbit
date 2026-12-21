use laravel::db::Transaction;

/// An interactive task never has subtasks, so its fix-up and correction rounds run on the task itself: their
/// `task_feedback_fixups` row names no subtask, keeps the requested change in `brief`, and is completed by
/// `completed_at` at the round's approval. Forward only: the table is rebuilt with a nullable `subtask_id` (SQLite lets
/// `UNIQUE` hold any number of `NULL`s), and every recorded fix-up is copied as it was.
pub(crate) const STATEMENTS: [&str; 4] = [
    "CREATE TABLE task_feedback_fixups_next (
        task_id      INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        source       TEXT NOT NULL,
        subtask_id   INTEGER UNIQUE REFERENCES tasks (id) ON DELETE CASCADE,
        brief        TEXT,
        completed_at TEXT,
        PRIMARY KEY (task_id, source)
    )",
    "INSERT INTO task_feedback_fixups_next (task_id, source, subtask_id)
     SELECT task_id, source, subtask_id FROM task_feedback_fixups",
    "DROP TABLE task_feedback_fixups",
    "ALTER TABLE task_feedback_fixups_next RENAME TO task_feedback_fixups",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
