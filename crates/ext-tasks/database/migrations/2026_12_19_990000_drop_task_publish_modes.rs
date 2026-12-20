use laravel::db::Transaction;

/// Every final approval now publishes one ready pull request, so the publish mode a task (`tasks.pr_mode`) or its
/// Project (`task_project_publish_modes`) chose is gone. Forward only: `task_publications` and its rows stay as they
/// are, and a task still holding an unpublished approval publishes it on its next resume or Gateway restart.
pub(crate) const STATEMENTS: [&str; 2] = [
    "DROP TABLE task_project_publish_modes",
    "ALTER TABLE tasks DROP COLUMN pr_mode",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
