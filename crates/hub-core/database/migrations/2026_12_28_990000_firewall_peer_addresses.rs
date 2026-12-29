use laravel::db::Transaction;

/// The addresses a node's peers dial, as the last firewall snapshot named them: a JSON list, which is empty when no peer
/// could reach the node. It is NULL while the node's agent takes none. They are no part of the snapshot's digest, so the Hub tells from here that they changed.
///
/// Additive only: a Hub rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN firewall_peer_addresses TEXT")
        .statement()
        .await?;
    Ok(())
}
