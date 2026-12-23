use laravel::db::Transaction;

/// Drops the retired legacy `macos_app_deliveries` table now that all Orbit app delivery
/// state lives in `tools` (`manager = 'orbit'`).
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("DROP TABLE IF EXISTS macos_app_deliveries")
        .statement()
        .await?;
    Ok(())
}
