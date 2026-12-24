use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE tools ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1))",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE node_maintenance_receipts (
            id TEXT PRIMARY KEY NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            completed_at TEXT,
            receipt TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    tx.query("CREATE INDEX node_maintenance_by_node ON node_maintenance_receipts (node, completed_at DESC, id DESC)")
        .statement()
        .await?;
    Ok(())
}
