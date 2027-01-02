use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE metrics_exporters ADD COLUMN native_cadvisor_port INTEGER
            CHECK (native_cadvisor_port BETWEEN 1 AND 65535)",
    )
    .statement()
    .await?;
    tx.query(
        "ALTER TABLE metrics_exporters ADD COLUMN native_cadvisor_earlier_port INTEGER
            CHECK (native_cadvisor_earlier_port BETWEEN 1 AND 65535)",
    )
    .statement()
    .await?;
    Ok(())
}
