use laravel::db::Transaction;

/// - `pull_requests.in_merge_queue` and `merge_queue_position`: GitHub's `isInMergeQueue` and `mergeQueueEntry.position`. NULL
///   is unknown, so an earlier row has neither until its next read.
/// - `pull_requests.merge_queue_error`: why the last read of the row could not tell them.
/// - `pr_sources.merge_queue_error`: why GitHub left whole pull requests out of the last list, or refused all of it, which no
///   row can record. `merge_queue_refused_at` is set for the second: no row read before then is known to be current.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE pull_requests ADD COLUMN in_merge_queue INTEGER",
        "ALTER TABLE pull_requests ADD COLUMN merge_queue_position INTEGER",
        "ALTER TABLE pull_requests ADD COLUMN merge_queue_error TEXT",
        "ALTER TABLE pr_sources ADD COLUMN merge_queue_error TEXT",
        "ALTER TABLE pr_sources ADD COLUMN merge_queue_refused_at TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
