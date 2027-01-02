use laravel::db::Transaction;

/// When each node's packages were last observed, which is looked at every minute. The evidence itself is large and not in it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE INDEX tools_observed_by_node ON tools (node, observed_at) WHERE observation IS NOT NULL")
        .statement()
        .await?;
    Ok(())
}
