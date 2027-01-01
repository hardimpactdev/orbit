use laravel::db::Transaction;

/// What a node stored here of an order on the message bus that ends its own agent, as JSON (`order_transports.receipt`,
/// `db::order_transports::store_receipt`). Null for every other order, and until the node did.
///
/// Additive only: a Hub rolled back to the previous release ignores it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE order_transports ADD COLUMN receipt TEXT")
        .statement()
        .await?;
    Ok(())
}
