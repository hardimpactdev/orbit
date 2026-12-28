use laravel::db::Transaction;

/// Nodes that may still hold a Cluster configuration as no member of that Cluster
/// (`db::clusters::record_departure`): a holder of the fleet Mailpit serves both paths around its membership change.
/// The row goes once the node dropped the configuration, or became a member again.
///
/// `cluster_id` references nothing: the configuration outlives a deleted Cluster.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE cluster_departures (
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            cluster_id INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (node, cluster_id)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
