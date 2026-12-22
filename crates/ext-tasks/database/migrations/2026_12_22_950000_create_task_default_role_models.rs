use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_default_role_models (
            role TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT,
            updated_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
