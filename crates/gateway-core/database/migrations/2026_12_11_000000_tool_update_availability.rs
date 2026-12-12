use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tools ADD COLUMN available_version TEXT")
        .statement()
        .await?;
    tx.query("ALTER TABLE tools ADD COLUMN needs_quit INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    tx.query("ALTER TABLE tools ADD COLUMN updates_checked_at TEXT")
        .statement()
        .await?;
    Ok(())
}
