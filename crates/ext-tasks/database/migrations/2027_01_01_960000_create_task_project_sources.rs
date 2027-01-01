use laravel::db::Transaction;

/// What Tasks knows of the source behind a Project's row in `task_project_observations`, which stays as it is: an earlier release
/// reads and writes that table on.
///
/// - `attempted_at` is when the source was last asked for, whatever came of it, and `attempted_source` which repository and configured
///   branch that was. `read_commit` is the commit it was read at, and `NULL`
///   when that failed: the recorded inventory is stale then.
/// - `superseded` has the commits of `branch` that a push left behind, as a JSON list, and `pushed_commit` the one it went to.
///   `pushed_at` is GitHub's time of that push, in seconds.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_project_sources (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            attempted_at TEXT,
            attempted_source TEXT,
            read_commit TEXT,
            branch TEXT,
            pushed_commit TEXT,
            pushed_at INTEGER,
            superseded TEXT NOT NULL DEFAULT '[]'
        )",
    )
    .statement()
    .await?;
    Ok(())
}
