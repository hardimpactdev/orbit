use laravel::db::Transaction;

/// The order in which the ends of Operations were recorded, for paging `operation:list` by duration.
///
/// An end is recorded after the time it gives (`finished_at`), and two can be recorded in the other order, so that time does not
/// tell what a reader could see. `end_recorded` does: writes go one after the other, and each end gets one more than the last
/// (`db::next_end`). The statement that records the end sets it. A trigger would count as a second changed row.
///
/// Additive only: a Hub rolled back to the previous release does not need it. What ended before this, or under such a Hub, has
/// none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE operations ADD COLUMN end_recorded INTEGER",
        "CREATE INDEX operations_end_recorded ON operations (end_recorded)",
        "CREATE INDEX operations_node_end_recorded ON operations (node, end_recorded)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
