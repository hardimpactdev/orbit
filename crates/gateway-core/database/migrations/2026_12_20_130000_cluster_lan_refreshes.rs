use laravel::db::Transaction;

/// A member's committed LAN address change that its active Router Cluster has not converged on yet
/// (`db::clusters::record_lan_refresh`).
///
/// `obsolete` is a JSON array of the member's earlier LAN addresses. The Router keeps admitting them as
/// `router_sources` until the refresh succeeds. `dns_pending` is set when the member joined or left the Cluster's
/// LAN members, so its private DNS answer must still be published. Repeating the same `node:update` retries the
/// refresh while a row remains. A successful refresh deletes the row.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE cluster_lan_refreshes (
            node TEXT NOT NULL PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            cluster_id INTEGER NOT NULL REFERENCES clusters (id) ON DELETE CASCADE,
            obsolete TEXT NOT NULL,
            dns_pending INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
