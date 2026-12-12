use laravel::db::Transaction;

/// A macOS runner target (node and `VMPal` template) per Project and per task. Both are optional and null on every existing
/// row, so existing Projects and tasks keep running Linux Instances.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_project_runners (
            project_id  INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            node        TEXT NOT NULL,
            vm_template TEXT NOT NULL
        )",
        "ALTER TABLE tasks ADD COLUMN runner_node TEXT",
        "ALTER TABLE tasks ADD COLUMN runner_template TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
