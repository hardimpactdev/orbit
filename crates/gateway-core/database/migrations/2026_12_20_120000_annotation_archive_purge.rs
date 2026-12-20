use laravel::db::Transaction;

/// The task archive purge of Hub annotations (`db::annotations`, `objects::screenshots`).
///
/// `archived_annotation_tasks` names every Task an explicit archive ended, the parent and each of its subtasks, so
/// the annotation store refuses late writes that name one without asking the Tasks extension. It has no foreign key to
/// `tasks`: annotations work whether or not Tasks is enabled, and a Task's archive outlives its row.
///
/// `annotation_purge_files` is the outbox of screenshot files whose rows were deleted: the purge and an annotation's
/// removal write a file's `storage_key` here in the transaction that deletes its `annotation_assets` row, and the
/// store unlinks the file only after that transaction commits. A row left by a failed unlink or a stopped Gateway is
/// retried at the next drain and at startup.
///
/// Additive only: a Hub rolled back to the previous release leaves the tables unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE archived_annotation_tasks (
            task_id INTEGER PRIMARY KEY,
            archived_at TEXT NOT NULL
        )",
        "CREATE TABLE annotation_purge_files (
            storage_key TEXT PRIMARY KEY,
            created_at TEXT NOT NULL
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
