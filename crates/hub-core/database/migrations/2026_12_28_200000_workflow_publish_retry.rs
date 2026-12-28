use laravel::db::Transaction;

/// When the publication of a `workflow` run's branch is tried again, and when it ended. The end orders the publications of
/// one branch, so that the next one knows which commit the Hub left there.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE project_schedule_runs ADD COLUMN publish_next_retry_at TEXT",
        "ALTER TABLE project_schedule_runs ADD COLUMN publish_ended_at TEXT",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
