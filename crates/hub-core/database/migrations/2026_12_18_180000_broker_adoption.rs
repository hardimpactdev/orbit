use laravel::db::Transaction;

/// `broker-adopt` (`db::broker::adopt`): SQLite itself keeps the `nats` role on one node at most, and the broker
/// settings row records what an adoption changed so `broker-unadopt` can undo exactly that.
///
/// A database may already hold `failed` `nats` rows on nodes whose agent never checked in: `other_role_holder`
/// ignored them, so a second node could take the role. Such a row stands for no broker (its agent never ran), so the
/// migration deletes it when another `nats` row exists; any other duplicate is a real conflict, and the migration
/// stops with the nodes named instead of choosing one.
///
/// Additive otherwise: a Hub rolled back to the previous release ignores the index's guarantee and the new columns.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "DELETE FROM node_roles
         WHERE role = 'nats' AND status = 'failed'
           AND (SELECT COUNT(*) FROM node_roles WHERE role = 'nats') > 1
           AND node IN (SELECT name FROM nodes WHERE seal_key IS NULL AND version IS NULL)",
    )
    .statement()
    .await?;
    if let Some(holders) = tx
        .query(
            "SELECT group_concat(node, ', ') FROM node_roles WHERE role = 'nats'
             HAVING COUNT(*) > 1",
        )
        .scalar::<String>()
        .await?
    {
        return Err(laravel::Error::msg(format!(
            "nodes {holders} all hold the nats role, which one node holds at most; remove it from all but one with \
             node:role:remove before starting this release"
        )));
    }
    for statement in [
        "CREATE UNIQUE INDEX node_roles_single_nats ON node_roles (role) WHERE role = 'nats'",
        "ALTER TABLE hub_broker_settings ADD COLUMN adopted_at TEXT",
        "ALTER TABLE hub_broker_settings ADD COLUMN adopted_placement INTEGER",
        "ALTER TABLE hub_broker_settings ADD COLUMN prior_settings TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
