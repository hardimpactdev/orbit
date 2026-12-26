use laravel::db::Transaction;

/// What the provider check found, by item (`codex@0.181.0`, or a model ID), with its validated details and the task it
/// went into. A caller can hand an item out again after the vendor moved on, so the details stay. A Hub without Tasks has
/// no task records, so the task is no foreign key.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE provider_updates (
            item TEXT PRIMARY KEY NOT NULL,
            details TEXT NOT NULL,
            task_id INTEGER NOT NULL,
            found_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
