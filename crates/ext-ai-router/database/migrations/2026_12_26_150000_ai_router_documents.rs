//! The AI Router's snapshot and public catalog, in place of the NATS KV bucket `orbit_ai_router_snapshot`.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE ai_router_documents (
            name    TEXT PRIMARY KEY CHECK (name IN ('snapshot', 'catalog')),
            version INTEGER NOT NULL UNIQUE,
            payload TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
