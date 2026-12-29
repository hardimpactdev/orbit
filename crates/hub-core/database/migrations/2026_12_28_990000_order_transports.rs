use laravel::db::Transaction;

/// Over which transport each order goes, while the fleet moves from NATS to the message bus (`db::order_transports`):
///
/// - `order_transports`: the transport of an order for a node, saved before the order is sent for the first time. For one on the
///   bus also until when, in Unix seconds, its node may begin it, as long as nobody knows that it ended (`unfinished_until`),
///   its action (`kind`), and whether it was ever sent with parameters that may be secret (`secrets`).
/// - `operations.orders_pinned`: whether the Hub that recorded the Operation saves that for its orders. Without it an order
///   that has no transport saved may have gone out over NATS already, as every order did before.
///
/// Additive only: a Hub rolled back to the previous release ignores both, sends over NATS and leaves `orders_pinned` at 0. Both
/// go once NATS carries no orders any more.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE order_transports (
            order_id TEXT NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            transport TEXT NOT NULL CHECK (transport IN ('nats', 'bus')),
            kind TEXT,
            unfinished_until INTEGER,
            secrets INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (order_id, node)
        )",
        "CREATE INDEX order_transports_node ON order_transports (node)",
        "CREATE INDEX order_transports_unfinished ON order_transports (node) WHERE unfinished_until IS NOT NULL",
        "ALTER TABLE operations ADD COLUMN orders_pinned INTEGER NOT NULL DEFAULT 0",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
