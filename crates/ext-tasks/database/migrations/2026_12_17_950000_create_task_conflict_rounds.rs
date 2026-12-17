use laravel::db::Transaction;

/// Confirmed-conflict rounds on a published task pull request (`task/resolve-conflicts`). One row per task, pull
/// request, pinned head and pinned base, so a racing signed event and `task:resolve-conflicts` find the same round. It
/// names the Operation that started it, how it started, the implementer turn's client request ID, whether the node
/// fetched the pinned base, the reviewer it replaced and, once published, the approved commit.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_conflict_rounds (
            id             INTEGER PRIMARY KEY,
            task_id        INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request   INTEGER NOT NULL,
            head           TEXT NOT NULL,
            base           TEXT NOT NULL,
            base_branch    TEXT NOT NULL,
            operation_id   TEXT NOT NULL,
            source         TEXT NOT NULL,
            request_id     TEXT NOT NULL,
            prepared       INTEGER NOT NULL DEFAULT 0,
            prior_reviewer TEXT,
            published      TEXT,
            created_at     TEXT NOT NULL,
            completed_at   TEXT,
            UNIQUE (task_id, pull_request, head, base)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
