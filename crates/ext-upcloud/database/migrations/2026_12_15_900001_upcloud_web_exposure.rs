use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE upcloud_firewalls ADD COLUMN public_web INTEGER")
        .statement()
        .await?;
    Ok(())
}
