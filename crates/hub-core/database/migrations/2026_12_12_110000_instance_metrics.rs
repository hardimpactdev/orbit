use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE instances ADD COLUMN metrics INTEGER")
        .statement()
        .await?;
    Ok(())
}
