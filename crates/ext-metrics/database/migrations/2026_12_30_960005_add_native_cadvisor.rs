use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE metrics_exporters ADD COLUMN native_cadvisor INTEGER NOT NULL DEFAULT 0
            CHECK (native_cadvisor IN (0, 1))",
    )
    .statement()
    .await?;
    Ok(())
}
