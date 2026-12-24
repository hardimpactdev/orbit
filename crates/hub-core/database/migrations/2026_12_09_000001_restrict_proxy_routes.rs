use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE routes ADD COLUMN restricted_proxy TEXT")
        .statement()
        .await?;
    Ok(())
}
