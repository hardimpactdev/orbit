use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_maintenance_rounds (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            week TEXT NOT NULL,
            task_ids TEXT NOT NULL,
            finished_at TEXT,
            PRIMARY KEY (project_id, week)
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE UNIQUE INDEX factory_maintenance_rounds_active
         ON factory_maintenance_rounds (project_id) WHERE finished_at IS NULL",
    )
    .statement()
    .await?;
    Ok(())
}
