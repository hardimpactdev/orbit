use laravel::db::Transaction;

/// What a node last got to connect to the message bus with (`db::bus_access`), so that a revocation the bus cannot confirm
/// knows whom it may still let in, also after a restart of the Hub:
///
/// - `nodes.bus_certified_at`: when its agent got a certificate.
/// - `nodes.bus_ticket_until`: when the last ticket for its person's app ends, in Unix seconds.
///
/// Additive only: a node's key stays `nodes.nats_key`, and a Hub rolled back to the previous release ignores the columns.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for column in ["bus_certified_at TEXT", "bus_ticket_until INTEGER"] {
        let statement = format!("ALTER TABLE nodes ADD COLUMN {column}");
        tx.query(laravel::db::AssertSqlSafe(statement))
            .statement()
            .await?;
    }
    Ok(())
}
