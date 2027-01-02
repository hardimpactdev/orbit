use laravel::db::Transaction;

/// When a live read found every selected check of `failed_sha` green after its recorded failure. The failure itself stays
/// for audits. A newer failure on the same head clears it, and a new head clears both.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_pull_state ADD COLUMN recovered_at TEXT")
        .statement()
        .await?;
    Ok(())
}
