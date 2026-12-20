use laravel::db::Transaction;

/// `task_annotation_batches`: every annotation batch a Project's annotator reservation accepted and where it went
/// (`crate::annotation`). Additive.
///
/// The primary key `(project_id, kind, batch_id)` makes an arrival idempotent: the same batch accepted again answers
/// its placement, even after the task it went to ended. `task_id` is the task the batch created (`created`) or reached
/// late; a held batch whose task gave the reservation back moves to the task that takes the Project next. A late batch
/// is `held` until a drain delivers it as an interactive follow-up turn (`turn`) or an open pull request's correction
/// round (`correction`); `annotations` keeps its text until then, and `delivery_id` names the one attempt its batches
/// are replayed under, so a retried delivery is the same turn or round. A row goes with its task and its Project.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_annotation_batches (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('annotator')),
            batch_id TEXT NOT NULL,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            annotations TEXT,
            annotations_sha256 TEXT NOT NULL,
            route TEXT NOT NULL CHECK (route IN ('created', 'held', 'turn', 'correction')),
            delivery_id TEXT,
            received_at TEXT NOT NULL,
            delivered_at TEXT,
            PRIMARY KEY (project_id, kind, batch_id)
        )",
        "CREATE INDEX task_annotation_batches_held ON task_annotation_batches (task_id, route)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
