use laravel::db::Transaction;

/// The order in which the ends of Operations were recorded, for paging `operation:list` by duration.
///
/// An end is recorded after the time it gives (`finished_at`), and two can be recorded in the other order, so that time does not
/// tell what a reader could see. `end_recorded` does: writes go one after the other, and each end gets more than all before it.
/// It is the time in microseconds, or one more than the last when the clock is not past that.
///
/// Additive only: triggers keep it for every writer, also for a Hub rolled back to the previous release. What ended before this
/// has none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE operations ADD COLUMN end_recorded INTEGER",
        "CREATE INDEX operations_end_recorded ON operations (end_recorded)",
        "CREATE INDEX operations_node_end_recorded ON operations (node, end_recorded)",
        "CREATE TRIGGER operations_ended_insert AFTER INSERT ON operations WHEN new.finished_at IS NOT NULL BEGIN
            UPDATE operations SET end_recorded = MAX(
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) * 1000,
                COALESCE((SELECT MAX(end_recorded) FROM operations), 0) + 1
            ) WHERE rowid = new.rowid;
        END",
        "CREATE TRIGGER operations_ended_update AFTER UPDATE OF finished_at ON operations
        WHEN old.finished_at IS NULL AND new.finished_at IS NOT NULL BEGIN
            UPDATE operations SET end_recorded = MAX(
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) * 1000,
                COALESCE((SELECT MAX(end_recorded) FROM operations), 0) + 1
            ) WHERE rowid = new.rowid;
        END",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
