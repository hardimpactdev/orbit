use laravel::db::Transaction;

/// Gives a macOS `VMPal` Instance's Conn record a second node port, the one its guest's Remote Control is forwarded
/// and published on (`conn_environments.remote_control_port`). Instances created before it keep `NULL`: they have no
/// Remote Control until they are created again.
///
/// Additive only: a Gateway rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE conn_environments ADD COLUMN remote_control_port INTEGER")
        .statement()
        .await?;
    tx.query(
        "CREATE UNIQUE INDEX conn_environments_node_remote_control_port
         ON conn_environments (node, remote_control_port) WHERE remote_control_port IS NOT NULL",
    )
    .statement()
    .await?;
    Ok(())
}
