use laravel::db::Transaction;

/// Marks a Tool the Hub recorded only for a Mac's Simulators. No earlier Tool is one.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tools ADD COLUMN for_devices INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    Ok(())
}
