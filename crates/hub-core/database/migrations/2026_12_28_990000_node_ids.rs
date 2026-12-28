use laravel::db::Transaction;

/// Gives every node an identity of its own, `nodes.id`, and makes every record that named a node hold it
/// (`db::node_ids::upgrade`).
///
/// Forward only, and not additive: an earlier release looks for names where this leaves identities. A Hub that a release
/// starts runs this once the updater has verified it, and undoes it when it then does not start
/// (`hub_release::candidate`). A later release refuses to go back to one without this migration.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    crate::db::node_ids::upgrade::migrate(tx).await
}
