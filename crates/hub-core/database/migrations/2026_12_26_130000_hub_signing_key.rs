use laravel::db::Transaction;

/// The Hub's ed25519 signing key (`db::hub_key`): one row, its private half encrypted with `APP_KEY`.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(crate::db::hub_key::CREATE_TABLE)
        .statement()
        .await?;
    Ok(())
}
