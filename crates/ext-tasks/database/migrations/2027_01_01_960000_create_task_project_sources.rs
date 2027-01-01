use laravel::db::Transaction;

/// What Tasks knows of the source behind a Project's row in `task_project_observations`, which stays as it is: an earlier release
/// reads and writes that table on.
///
/// - `attempted_at` is when a read of the source ended last, whatever came of it, and `attempted_source` the repository and configured
///   branch that it was of. It is `NULL` from before a read begins until it ends, so one that is cut off is not taken for recent.
/// - `read_commit` is the commit that the last read confirmed. Without it nothing confirms what is recorded.
/// - `public_commit` is the commit of the recorded inventory if the last read was of the public repository. No other read leaves one,
///   so it tells nothing of a checkout in the fleet.
/// - `pushed_commit` is where `branch` is, as the last push or read of the public repository told, and `pushed_at` GitHub's time of that
///   push in seconds. `superseded` has the commits that the branch left last, as a JSON list.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_project_sources (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            attempted_at TEXT,
            attempted_source TEXT,
            read_commit TEXT,
            public_commit TEXT,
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
