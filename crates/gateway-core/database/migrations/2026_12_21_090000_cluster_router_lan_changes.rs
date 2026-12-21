use laravel::db::Transaction;

/// The active Router's committed LAN address change that its Cluster has not converged on yet
/// (`db::clusters::record_router_lan_change`). At most one per Cluster: the Router stays selected throughout.
///
/// `obsolete` is a JSON array of the Router's earlier LAN addresses that Route owners keep admitting as
/// `member_sources` until the cutover ends. `published_lan` is the Router LAN address the last acknowledged private
/// DNS answer names (NULL for none), and `dns_published` is set once the hub acknowledged the answer for the
/// Router's current address. Repeating the same `node:update`, a Gateway restart, or a full Router apply finishes the
/// change; the row is deleted only after convergence.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE cluster_router_lan_changes (
            cluster_id INTEGER NOT NULL PRIMARY KEY REFERENCES clusters (id) ON DELETE CASCADE,
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            obsolete TEXT NOT NULL,
            published_lan TEXT,
            dns_published INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
