use laravel::db::Transaction;

/// Every node with an agent has the core agent Tool. Self-enrolled nodes were marked as running an agent without
/// one, so their agent version was never recorded.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "INSERT INTO tools (node, manager, package, status, owned, created_at, updated_at)
         SELECT name, 'agent', 'orbit-agent', 'installed', 1, created_at, created_at
         FROM nodes
         WHERE agent = 1
           AND NOT EXISTS (
               SELECT 1 FROM tools t
               WHERE t.node = nodes.name
                 AND t.manager IN ('agent', 'orbit')
                 AND t.package = 'orbit-agent'
           )
         ON CONFLICT (node, manager, package) DO NOTHING",
    )
    .statement()
    .await?;
    Ok(())
}
