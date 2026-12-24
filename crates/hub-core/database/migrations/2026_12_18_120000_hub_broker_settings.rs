use laravel::db::Transaction;

/// The single row of the Hub's NATS broker address settings (`db::broker`): its owner, the URL the Hub dials and the
/// URL agents dial. It holds no credential or seed. Without the row the Gateway uses `ORBIT_NATS_URL` and
/// `ORBIT_AGENT_NATS_URL`, so an env-only deployment is unchanged.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(crate::db::broker::CREATE_TABLE).statement().await?;
    Ok(())
}
