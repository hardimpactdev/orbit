use laravel::db::Transaction;

/// The member upstream (`address:port`) the active Router last applied for a member whose Cluster LAN refresh is
/// unfinished (`db::clusters::record_lan_refresh`). Live Router rebuilds keep proxying the member's sites there until
/// the refresh's probe of the new upstream passes. NULL when the member served no private Route through the Router,
/// or for a row recorded before this column existed: rebuilds then use the member's saved addresses.
///
/// Additive only: a Hub rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE cluster_lan_refreshes ADD COLUMN applied_upstream TEXT")
        .statement()
        .await?;
    Ok(())
}
