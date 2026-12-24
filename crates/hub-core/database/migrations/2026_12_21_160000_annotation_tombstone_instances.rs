use laravel::db::Transaction;

/// The Instance a removed annotation was filed for (`annotations.instance_id` at its removal), so a change list read by
/// an Instance caller names only the removals of its own Instance. NULL for a tombstone written before this column
/// existed, or for an annotation without an Instance.
///
/// Additive only: a Hub rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE annotation_tombstones ADD COLUMN instance_id INTEGER")
        .statement()
        .await?;
    Ok(())
}
