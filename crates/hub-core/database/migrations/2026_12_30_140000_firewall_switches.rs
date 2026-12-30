use laravel::db::Transaction;

/// What the Hub remembers of a switch between legacy and strict access (`firewall::snapshot::switch`):
///
/// - `nodes.firewall_switch`: the switch that runs or that nobody could settle yet, with the number and content of its snapshot
///   (`db::firewall::Switch`). `nodes.firewall_access` stays what the node confirmed until then.
/// - `nodes.firewall_highest`: the highest number ever given out or reserved for the node, also for a switch that was taken back.
///   No number is given out twice. 0 for a node whose numbers are all from before this: then its last one is the highest.
/// - `firewall_revisions.access`: the access of each former snapshot. All of those from before this were legacy.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE nodes ADD COLUMN firewall_switch TEXT",
        "ALTER TABLE nodes ADD COLUMN firewall_highest INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE firewall_revisions ADD COLUMN access TEXT NOT NULL DEFAULT 'legacy'
            CHECK (access IN ('legacy', 'strict'))",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
