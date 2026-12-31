use laravel::db::Transaction;

/// `firewall_rules.waiting` marks an allow kept for a node where an active `ufw` decides: nothing sends it.
///
/// Additive only: a Hub rolled back to the previous release ignores the column. To that one the rule is `provisioning` and the node
/// does not hold it, so it stays out of every snapshot there too.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE firewall_rules ADD COLUMN waiting INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    Ok(())
}
