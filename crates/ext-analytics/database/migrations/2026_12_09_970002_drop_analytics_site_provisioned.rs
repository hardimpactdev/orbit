use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE analytics_tracking DROP COLUMN provisioned")
        .statement()
        .await?;
    Ok(())
}
