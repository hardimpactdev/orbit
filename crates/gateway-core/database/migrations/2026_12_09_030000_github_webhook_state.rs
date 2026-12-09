use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE github_app ADD COLUMN webhook_domain TEXT",
        "ALTER TABLE github_app ADD COLUMN webhook_route_id INTEGER",
        "ALTER TABLE github_app ADD COLUMN webhook_configured_at TEXT",
        "ALTER TABLE routes ADD COLUMN github_webhook INTEGER NOT NULL DEFAULT 0 CHECK (github_webhook IN (0, 1))",
        "CREATE TABLE github_webhook_deliveries (
            guid TEXT PRIMARY KEY NOT NULL,
            delivery_id INTEGER,
            event TEXT NOT NULL,
            received_at TEXT NOT NULL
        )",
        "CREATE INDEX github_webhook_deliveries_recent ON github_webhook_deliveries (received_at DESC, guid DESC)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
