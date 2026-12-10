use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tools ADD COLUMN display_name TEXT")
        .statement()
        .await?;
    Ok(())
}
