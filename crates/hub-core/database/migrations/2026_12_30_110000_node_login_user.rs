use laravel::db::Transaction;

/// The OS account a node's Remote Control Terminal runs as (`nodes.login_user`). Null, as on every node from before, means
/// that nobody named one.
///
/// Additive only: a Hub rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN login_user TEXT")
        .statement()
        .await?;
    Ok(())
}
