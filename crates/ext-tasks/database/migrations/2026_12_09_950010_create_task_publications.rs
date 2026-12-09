use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_project_publish_modes (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            mode TEXT NOT NULL
        )",
        "ALTER TABLE tasks ADD COLUMN pr_mode TEXT",
        "CREATE TABLE task_publications (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request TEXT NOT NULL
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
