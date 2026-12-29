use laravel::db::Transaction;

/// The confirmed defects outside its task that an accepted review reported. The review handoff's own receipt never holds
/// them. `defect` is a digest of the path, symbol and the ID the reviewer gave the failure: every report of one defect in a
/// task ends at the same filed task.
///
/// `filed_at` is set once the Backlog task exists. It stays when someone deletes that task, so no later report files it
/// again. Until then `next_at` is when Orbit tries (again), and `last_error` is the code of the last failure.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_review_defects (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id       INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            handoff_id    INTEGER NOT NULL REFERENCES task_handoffs (id) ON DELETE CASCADE,
            defect        TEXT NOT NULL,
            report        TEXT NOT NULL,
            filed_task_id INTEGER REFERENCES tasks (id) ON DELETE SET NULL,
            filed_at      TEXT,
            attempts      INTEGER NOT NULL DEFAULT 0,
            next_at       TEXT,
            last_error    TEXT,
            created_at    TEXT NOT NULL,
            CHECK ((filed_at IS NULL) = (next_at IS NOT NULL)),
            UNIQUE (handoff_id, defect)
        )",
        "CREATE INDEX task_review_defects_defect ON task_review_defects (task_id, defect)",
        "CREATE INDEX task_review_defects_filed ON task_review_defects (filed_task_id)",
        "CREATE INDEX task_review_defects_due ON task_review_defects (next_at) WHERE next_at IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
