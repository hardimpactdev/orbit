use laravel::db::Transaction;

/// The single status row of the hourly encrypted Hub backup (`hub_backup`). It holds no secret:
/// errors are sanitized before they are stored.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE hub_backup_status (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            last_attempt_at TEXT,
            last_success_at TEXT,
            last_generation TEXT,
            last_failure_stage TEXT,
            last_error_sanitized TEXT
        )",
    )
    .statement()
    .await?;
    Ok(())
}
