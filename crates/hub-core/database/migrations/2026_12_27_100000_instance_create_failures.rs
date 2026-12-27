use laravel::db::Transaction;

/// The confirmed node or provisioning failure of a task Instance's latest create (`crate::db::create_failures`). An
/// Operation's steps go when it ends, so the typed cause is kept here, for core and the tasks extension only. A row goes
/// with its Instance.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE instance_create_failures (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            operation_id TEXT NOT NULL,
            cause TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
