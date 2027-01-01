use laravel::db::Transaction;

/// What `insights:pull-requests` needs to tell a number from one that nobody could know.
///
/// - `pr_sources.connected_at`: since when the Hub reads this repository for the Project. What ended before that is only known
///   in part, as the first sync stores every open pull request and the last 30 that ended.
/// - `pr_refusals`: the Projects whose projection was purged because GitHub ended the access to their repository, with the last
///   time it was read completely. The next read that GitHub answers removes the row.
///
/// Nobody recorded since when the existing sources are read. They get the earliest time from which their rows are known to be
/// complete: the oldest read of a row, or when the 30th of the last ended ones changed, as each sync read that many. With fewer
/// ended ones every pull request is there, and the Project's own creation is the limit.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE pr_sources ADD COLUMN connected_at TEXT",
        "UPDATE pr_sources SET connected_at = CASE WHEN last_reconciled_at IS NULL THEN updated_at ELSE max(
             (SELECT p.created_at FROM projects p WHERE p.id = pr_sources.project_id),
             min(
                 coalesce((SELECT min(q.synced_at) FROM pull_requests q WHERE q.project_id = pr_sources.project_id), updated_at),
                 coalesce((SELECT strftime('%Y-%m-%d %H:%M:%S+00:00', q.updated_at) FROM pull_requests q
                           WHERE q.project_id = pr_sources.project_id AND q.state <> 'open'
                           ORDER BY q.updated_at DESC LIMIT 1 OFFSET 29), '')
             )
         ) END",
        "CREATE TABLE pr_refusals (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            last_reconciled_at TEXT
        )",
        "CREATE INDEX pull_requests_opened ON pull_requests (project_id, created_at)",
        "CREATE INDEX pull_requests_ended
         ON pull_requests (project_id, coalesce(merged_at, closed_at, updated_at))
         WHERE state <> 'open'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
