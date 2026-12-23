use laravel::db::Transaction;

/// Commands requested by a check, with their outcomes but no output.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_checks ADD COLUMN deliverables TEXT NOT NULL DEFAULT '[]'")
        .statement()
        .await?;
    Ok(())
}
