use laravel::db::Transaction;

/// No row means the Project still infers placement from runner settings.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_project_execution (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            execution TEXT NOT NULL CHECK (execution IN ('web_lab', 'mac_runner'))
        )",
    )
    .statement()
    .await?;
    Ok(())
}
