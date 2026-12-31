use laravel::db::Transaction;

/// The histogram of the time from a merge to its first production release (`db::counters`, `delivery_ms`) stands at zero for
/// each Project from here on. No merge from before counts.
///
/// Additive only: a Hub rolled back to the previous release ignores these rows.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "INSERT INTO counters
         SELECT 'delivery_ms', id, 'sum', '', 0, strftime('%Y-%m-%d %H:%M:%f+00:00', 'now'), 1 FROM projects",
    )
    .statement()
    .await?;
    Ok(())
}
