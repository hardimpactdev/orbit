use laravel::db::Transaction;

/// The pending broker handoff of a `nats` relocation (`db::broker::begin_handoff`): the broker the Hub moves to,
/// recorded at the relocation's cutover while the stored settings still name the old broker. At its next start the
/// Gateway dials the old broker while it still answers and the new one once the old one is fenced.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE hub_broker_handoff (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            operation_id TEXT NOT NULL,
            hub_url TEXT NOT NULL,
            agent_url TEXT NOT NULL,
            created_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
