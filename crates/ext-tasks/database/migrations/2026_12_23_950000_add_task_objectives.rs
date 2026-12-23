use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tasks ADD COLUMN objectives TEXT CHECK (objectives IS NULL OR json_valid(objectives))")
        .statement()
        .await?;
    Ok(())
}
