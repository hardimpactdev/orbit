use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_instances (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            name TEXT NOT NULL UNIQUE,
            instance_id INTEGER UNIQUE
        )",
    )
    .statement()
    .await?;
    Ok(())
}
