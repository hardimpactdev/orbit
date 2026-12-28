use laravel::db::Transaction;

/// What a node got to connect to the message bus with (`db::bus_access`), so that a revocation the bus cannot confirm knows
/// whom it may still let in, also after a restart of the Hub:
///
/// - `nodes.bus_certified_at`: when its agent last got a certificate.
/// - `bus_tickets`: until when, in Unix seconds, tickets for its person's app count, and on which bus. `void` once that bus
///   stopped: one that starts again knows nobody.
///
/// Additive only: a node's key stays `nodes.nats_key`, and a Hub rolled back to the previous release ignores both.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN bus_certified_at TEXT")
        .statement()
        .await?;
    tx.query(
        "CREATE TABLE bus_tickets (
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            bus TEXT NOT NULL,
            generation TEXT NOT NULL,
            until INTEGER NOT NULL,
            void INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (node, bus, generation)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
