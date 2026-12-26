use laravel::db::Transaction;

/// What the provider check found, by item (`codex@0.181.0`, or a model ID), with the task it went into. A Hub without
/// Tasks has no task records, so the task is no foreign key.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE provider_updates (
            item TEXT PRIMARY KEY NOT NULL,
            task_id INTEGER NOT NULL,
            found_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
