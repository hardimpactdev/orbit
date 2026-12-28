use laravel::db::Transaction;

/// Gives captures from Conn's browser the surface's present name, the only one the API takes and documents. Their
/// fingerprints stay as recorded.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("UPDATE annotations SET surface = 'conn_browser' WHERE surface = 'commander_browser'")
        .statement()
        .await?;
    Ok(())
}
