use laravel::db::Transaction;

/// The numbered firewall snapshot of a node: the last revision and content digest the Hub gave out, and the rule change
/// it waits for. `nodes.firewall_stale` marks a node whose Cluster LAN peers changed since that number, until the Hub
/// numbers what it wants now. `nodes.firewall_conflict` marks a node that said it holds something this Hub never sent it.
/// `firewall_rules.held` says whether the last acknowledged snapshot held the rule; it stays empty for an
/// existing rule until the node's own list says so.
///
/// Additive only: a Hub rolled back to the previous release ignores the columns, and its new rules leave `held` empty.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE nodes ADD COLUMN firewall_revision INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE nodes ADD COLUMN firewall_digest TEXT",
        "ALTER TABLE nodes ADD COLUMN firewall_change TEXT",
        "ALTER TABLE nodes ADD COLUMN firewall_stale INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE nodes ADD COLUMN firewall_conflict INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE firewall_rules ADD COLUMN held INTEGER",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
