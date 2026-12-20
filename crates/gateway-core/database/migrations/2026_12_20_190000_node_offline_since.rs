use laravel::db::Transaction;

/// Persists the timestamp a node went offline (`nodes.offline_since`), cleared when it comes back
/// online, so `node:show` still reports "offline since T" after a Hub restart.
///
/// Additive only: a Gateway rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN offline_since TEXT")
        .statement()
        .await?;
    Ok(())
}
