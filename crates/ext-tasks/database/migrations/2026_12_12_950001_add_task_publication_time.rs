use laravel::db::Transaction;

/// When Orbit first published a task's pull request. A row published before this column stays null: its time is unknown.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_publications ADD COLUMN published_at TEXT")
        .statement()
        .await?;
    Ok(())
}
