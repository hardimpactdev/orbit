use laravel::db::Transaction;

/// `nodes.bus_certified_at` says when a node last got the certificate it connects to the message bus with
/// (`db::bus_access`).
///
/// Additive only: a node's key stays `nodes.nats_key`, and a Hub rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN bus_certified_at TEXT")
        .statement()
        .await?;
    Ok(())
}
