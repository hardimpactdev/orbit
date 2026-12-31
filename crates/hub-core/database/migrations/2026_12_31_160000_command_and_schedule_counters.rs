use laravel::db::Transaction;

/// Durable event counters for recorded commands and ended schedule runs (`db::counters`):
///
/// - `counter_labels` also takes the commands (`command`), their callers (`caller`) and error codes (`code`), and the schedules
///   (`schedule`) that have series of their own. SQLite cannot change a `CHECK`, so the table is made again with its rows.
/// - `counted_schedule_runs`: the ends of runs that a node reported and that count already. A node sends a report again until it
///   has an answer. `finished_at` is in milliseconds. Only the last week before the newest end of each Schedule stays.
///
/// Nothing before this migration counts, and each series starts with its first event.
///
/// A Hub rolled back to the previous release goes on with the same labels and ignores the rest.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE counter_labels_new (
            family TEXT NOT NULL CHECK (family IN ('kind', 'model', 'command', 'caller', 'code', 'schedule')),
            label_1 TEXT NOT NULL,
            label_2 TEXT NOT NULL,
            PRIMARY KEY (family, label_1, label_2)
        ) WITHOUT ROWID",
        "INSERT INTO counter_labels_new SELECT family, label_1, label_2 FROM counter_labels",
        "DROP TABLE counter_labels",
        "ALTER TABLE counter_labels_new RENAME TO counter_labels",
        "CREATE TABLE counted_schedule_runs (
            schedule_id TEXT NOT NULL REFERENCES schedules (id) ON DELETE CASCADE,
            finished_at INTEGER NOT NULL,
            trigger TEXT NOT NULL,
            PRIMARY KEY (schedule_id, finished_at, trigger)
        ) WITHOUT ROWID",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
