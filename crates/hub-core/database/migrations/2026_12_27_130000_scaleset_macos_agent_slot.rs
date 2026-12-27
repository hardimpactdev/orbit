use laravel::db::Transaction;

/// Names the slot an Orbit Agent reports for a native macOS Scale Set assignment `agent_slot`.
///
/// Forward only: an earlier release does not find the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE ci_scaleset_macos_assignments RENAME COLUMN technician_slot TO agent_slot",
    )
    .statement()
    .await?;
    Ok(())
}
