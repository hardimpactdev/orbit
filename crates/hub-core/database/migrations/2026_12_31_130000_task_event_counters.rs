use laravel::db::Transaction;

/// More durable event counters for tasks (`db::counters`): the merges of each Project, its reviews by verdict, and the time from
/// the start of a task to its merge and to its completion.
///
/// Each starts now at zero for every Project, in the epoch that goes on. Nothing before this migration counts.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "INSERT INTO counters (series, label_1, label_2, label_3, value, baseline_at, from_zero)
         SELECT s.column1, p.id, s.column2, s.column3, 0, strftime('%Y-%m-%d %H:%M:%f+00:00', 'now'), 1
         FROM projects p,
              (VALUES ('merges', '', ''), ('reviews', 'approved', ''), ('reviews', 'changes_requested', ''),
                      ('cycle_ms', 'merge', 'sum'), ('cycle_ms', 'completion', 'sum')) s",
    )
    .statement()
    .await?;
    Ok(())
}
