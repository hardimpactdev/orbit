use laravel::db::Transaction;

/// What keeps a freed WireGuard address from the next node while a strict node may still admit the former one
/// (`db::address_waits`):
///
/// - `nodes.firewall_sources`: the WireGuard addresses in the source sets of the last numbered snapshot, and the revision they
///   are of: `{"revision": 7, "addresses": ["10.44.0.5"]}`. An earlier release gives numbers without them. NULL while the
///   node's agent takes no exposures.
/// - `wireguard_address_waits`: a freed address and each strict node that may still admit it, with the first revision that
///   leaves it out (NULL until the Hub numbered one). `former_node` had the address and can take it back.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE nodes ADD COLUMN firewall_sources TEXT",
        "CREATE TABLE wireguard_address_waits (
            address TEXT NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
            revision INTEGER,
            former_node TEXT REFERENCES nodes (id) ON DELETE SET NULL,
            PRIMARY KEY (address, node)
        )",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
