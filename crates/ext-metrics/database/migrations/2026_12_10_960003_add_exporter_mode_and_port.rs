use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE metrics_exporters ADD COLUMN mode TEXT NOT NULL DEFAULT 'docker'
         CHECK (mode IN ('docker', 'external'))",
    )
    .statement()
    .await?;
    tx.query(
        "ALTER TABLE metrics_exporters ADD COLUMN port INTEGER NOT NULL DEFAULT 19100
         CHECK (port BETWEEN 1 AND 65535)",
    )
    .statement()
    .await?;
    Ok(())
}
