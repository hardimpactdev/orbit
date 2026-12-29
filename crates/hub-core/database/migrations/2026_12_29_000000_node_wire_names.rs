use laravel::db::Transaction;

/// Lets the agents that know themselves by their node's name move to its identity, `nodes.id` (`db::node_wire`).
///
/// Not additive for the fleet: a node that moved speaks as its identity for good, which an earlier release refuses. So an
/// earlier release is no way back from this one (`db::hub_names::MIGRATION`).
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    crate::db::node_wire::migrate(tx).await
}
