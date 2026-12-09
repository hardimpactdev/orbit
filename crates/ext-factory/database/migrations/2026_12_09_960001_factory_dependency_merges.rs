use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_dependency_merges (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            task_id INTEGER NOT NULL,
            group_id INTEGER NOT NULL,
            position INTEGER NOT NULL,
            PRIMARY KEY (project_id, task_id),
            UNIQUE (project_id, group_id, position)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
