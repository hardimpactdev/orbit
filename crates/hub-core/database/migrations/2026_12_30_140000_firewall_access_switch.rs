use laravel::db::Transaction;

/// What a switch of one node's access needs (`db::firewall::Switch`):
///
/// - `nodes.firewall_switch`: the snapshot that the running switch sends, apart from the confirmed one, until the node's own
///   report settles it.
/// - `nodes.firewall_reserved`: the highest revision that a switch ever reserved. Every later number is above it, also when the
///   node put that snapshot back.
/// - `firewall_revisions.access`: the access of a snapshot the Hub gave out. NULL is one that an earlier release numbered, of
///   which nobody recorded it. Until now no node could get another access than legacy, so what is here is that.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it and keeps the access of each node.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE nodes ADD COLUMN firewall_switch TEXT",
        "ALTER TABLE nodes ADD COLUMN firewall_reserved INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE firewall_revisions ADD COLUMN access TEXT CHECK (access IN ('legacy', 'strict'))",
        "INSERT INTO firewall_revisions (node, revision, digest)
         SELECT id, firewall_revision, firewall_digest FROM nodes WHERE firewall_digest IS NOT NULL
         ON CONFLICT (node, revision) DO NOTHING",
        "UPDATE firewall_revisions SET access = 'legacy'
         WHERE node IN (SELECT id FROM nodes WHERE firewall_access = 'legacy')",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
