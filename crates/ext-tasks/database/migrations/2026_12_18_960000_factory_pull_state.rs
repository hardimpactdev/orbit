use laravel::db::Transaction;

/// What the merge queue must remember about one pull request between reads, keyed by its head: the first red check on
/// a head, which vetoes queue admission until a new commit is pushed even when a rerun turns it green, and GitHub's last
/// dequeue of the head, which holds a manual dequeue until a new commit is pushed.
///
/// Legacy and read-only: Tasks copied its rows into `task_pull_state` at the switchover and owns them since. Nothing writes here;
/// the table stays for a rollback until a later migration drops it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_pull_state (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            failed_sha TEXT,
            failed_check TEXT,
            failed_check_id INTEGER,
            failed_run_id INTEGER,
            failed_at TEXT,
            dequeued_sha TEXT,
            dequeued_reason TEXT,
            dequeued_group_sha TEXT,
            dequeued_at TEXT,
            PRIMARY KEY (project_id, pull_request)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
