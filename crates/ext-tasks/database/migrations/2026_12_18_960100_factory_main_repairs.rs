use laravel::db::Transaction;

/// The shared repair task for one check that is red on a Project's base branch: while it is active, a task pull request
/// whose every red check is also red on that branch waits for it instead of spending its own red CI rounds.
///
/// Legacy and read-only: Tasks copied its rows into `task_main_repairs` at the switchover and owns them since. Nothing writes here;
/// the table stays for a rollback until a later migration drops it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_main_repairs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            base_branch TEXT NOT NULL,
            base_sha TEXT NOT NULL,
            check_name TEXT NOT NULL,
            task_id INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            finished_at TEXT
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE UNIQUE INDEX factory_main_repairs_active
         ON factory_main_repairs (project_id, base_branch, check_name) WHERE finished_at IS NULL",
    )
    .statement()
    .await?;
    Ok(())
}
