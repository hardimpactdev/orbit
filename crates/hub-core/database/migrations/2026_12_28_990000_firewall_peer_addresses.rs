use laravel::db::Transaction;

/// The addresses a node's peers dial, as the last firewall snapshot named them: a JSON list, empty before the first one.
/// They are no part of the snapshot's digest, so the Hub tells from here that they changed.
///
/// Additive only: a Hub rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN firewall_peer_addresses TEXT NOT NULL DEFAULT '[]'")
        .statement()
        .await?;
    Ok(())
}
