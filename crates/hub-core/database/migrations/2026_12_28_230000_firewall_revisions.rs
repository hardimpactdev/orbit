use laravel::db::Transaction;

/// The firewall snapshots the Hub gave out to a node before the current one, which `nodes.firewall_revision` keeps. A node
/// that put an earlier table back asks the Hub to confirm the revision it still holds
/// ([`orbit_proto::firewall::confirm`]).
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE firewall_revisions (
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            revision INTEGER NOT NULL,
            digest TEXT NOT NULL,
            PRIMARY KEY (node, revision)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
