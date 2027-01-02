use laravel::db::Transaction;

/// Counts each new row of `task_attention_events` in the Hub's durable event counters, by Project and reason. Triggers on `tasks`
/// make those rows, whichever statement flags the task, so this is a trigger as well: the count is in the same transaction.
/// The same reason again makes no row and counts nothing.
///
/// A reason is a constant (`AttentionReason`). One that does not look like it, or that comes after 64 others, counts as `other`, so
/// no text of a person or an agent becomes a label. The flag's message is never read.
///
/// Nothing before this migration counts. Additive only: a Hub rolled back to the previous release goes on counting and shows none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TRIGGER task_attention_events_counted AFTER INSERT ON task_attention_events
         BEGIN
             INSERT INTO counters (series, label_1, label_2, label_3, value, baseline_at, from_zero)
             SELECT 'attention', t.project_id,
                    CASE WHEN length(NEW.reason) BETWEEN 1 AND 100 AND NEW.reason NOT GLOB '*[^a-z_]*'
                              AND (EXISTS (SELECT 1 FROM counters WHERE series = 'attention' AND label_2 = NEW.reason)
                                   OR (SELECT count(DISTINCT label_2) FROM counters
                                       WHERE series = 'attention' AND label_2 <> 'other') < 64)
                         THEN NEW.reason ELSE 'other' END,
                    '', 1, strftime('%Y-%m-%d %H:%M:%f+00:00', 'now'), 0
             FROM tasks t WHERE t.id = NEW.task_id
             ON CONFLICT DO UPDATE SET value = min(value + 1, 9007199254740991);
         END",
    )
    .statement()
    .await?;
    Ok(())
}
