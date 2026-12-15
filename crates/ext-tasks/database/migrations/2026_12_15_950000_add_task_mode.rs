use laravel::db::Transaction;

/// Optional task execution mode (`automated` or `interactive`). Null on existing rows means `automated`, so existing
/// tasks keep their automated lifecycle unchanged.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tasks ADD COLUMN mode TEXT")
        .statement()
        .await?;
    Ok(())
}
