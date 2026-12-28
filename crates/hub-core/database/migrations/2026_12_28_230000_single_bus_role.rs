use laravel::db::Transaction;

/// SQLite itself keeps the `bus` role on one node at most, whatever its status. No earlier release knows the role, so no
/// row can conflict.
///
/// Additive only: a Hub rolled back to the previous release has no `bus` role and ignores the index.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE UNIQUE INDEX node_roles_single_bus ON node_roles (role) WHERE role = 'bus'")
        .statement()
        .await?;
    Ok(())
}
