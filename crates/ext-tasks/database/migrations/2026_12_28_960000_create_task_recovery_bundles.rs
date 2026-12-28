use laravel::db::Transaction;

/// The commits a cancelled task left unpublished, as a Git bundle the Hub proved to restore (`task/cancel`). Additive.
///
/// `bundle` holds `branch` at `head_commit` without what `base_commit` holds, a commit on the `base_branch` of
/// `repository`. `sha256` and `size_bytes` are of the bundle itself. A row never changes and stays with its task, also
/// once the task is archived: it is the only copy of that work.
pub(crate) const STATEMENTS: [&str; 1] = ["CREATE TABLE task_recovery_bundles (
        id          INTEGER PRIMARY KEY,
        task_id     INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        repository  TEXT NOT NULL,
        branch      TEXT NOT NULL,
        head_commit TEXT NOT NULL,
        base_branch TEXT NOT NULL,
        base_commit TEXT NOT NULL,
        sha256      TEXT NOT NULL,
        size_bytes  INTEGER NOT NULL CHECK (size_bytes > 0),
        bundle      BLOB NOT NULL,
        created_at  TEXT NOT NULL,
        UNIQUE (task_id, head_commit)
    )"];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
