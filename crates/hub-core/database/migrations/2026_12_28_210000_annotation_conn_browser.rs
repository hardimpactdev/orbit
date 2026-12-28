use laravel::db::Transaction;

/// Gives captures from Conn's browser the surface's present name, the only one the API takes and documents. Fingerprints
/// and request receipts stay valid as recorded: `db::annotations::capture_fingerprint` still hashes the former name.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("UPDATE annotations SET surface = 'conn_browser' WHERE surface = 'commander_browser'")
        .statement()
        .await?;
    Ok(())
}
