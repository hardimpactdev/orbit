use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE analytics_tracking (
            instance_id INTEGER PRIMARY KEY,
            domain      TEXT NOT NULL UNIQUE,
            host        TEXT NOT NULL UNIQUE,
            provisioned INTEGER NOT NULL DEFAULT 0
        )",
    )
    .statement()
    .await?;
    Ok(())
}
