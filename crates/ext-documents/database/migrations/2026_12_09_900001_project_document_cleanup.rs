use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE project_document_cleanup (storage_key TEXT PRIMARY KEY NOT NULL, created_at TEXT NOT NULL)")
        .statement()
        .await?;
    Ok(())
}
