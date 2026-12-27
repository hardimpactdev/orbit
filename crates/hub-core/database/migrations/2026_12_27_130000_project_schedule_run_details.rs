use laravel::db::Transaction;

/// What a run says about how it ended, and the indexes its history and its open runs are read by.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        // Redacted and bounded before they are stored.
        "ALTER TABLE project_schedule_runs ADD COLUMN summary TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN error TEXT",
        "CREATE INDEX project_schedule_runs_history
            ON project_schedule_runs (project_schedule_id, created_at, id)",
        "CREATE INDEX project_schedule_runs_open
            ON project_schedule_runs (schedule_id) WHERE status IN ('queued', 'running')",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
