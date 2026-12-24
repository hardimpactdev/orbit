use laravel::db::Transaction;

/// Migrates existing core `orbit-agent` Tool rows from legacy `manager = 'agent'` to unified
/// `manager = 'orbit'`. Idempotent when an `('orbit', 'orbit-agent')` row already exists for a
/// node.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "DELETE FROM tools
         WHERE manager = 'agent'
           AND package = 'orbit-agent'
           AND EXISTS (
               SELECT 1 FROM tools existing
               WHERE existing.node = tools.node
                 AND existing.manager = 'orbit'
                 AND existing.package = 'orbit-agent'
           )",
        "UPDATE tools
         SET manager = 'orbit'
         WHERE manager = 'agent' AND package = 'orbit-agent'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
