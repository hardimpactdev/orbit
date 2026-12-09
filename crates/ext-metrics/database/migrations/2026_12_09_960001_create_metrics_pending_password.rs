use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE metrics_pending_password (
            id       INTEGER PRIMARY KEY CHECK (id = 1),
            password TEXT NOT NULL /* Encrypted<String> */
        )",
    )
    .statement()
    .await?;
    // Existing placements need a new Grafana container without its bootstrap password in Docker config.
    tx.query(
        "ALTER TABLE metrics_stack ADD COLUMN readiness TEXT NOT NULL DEFAULT 'replace_grafana'
         CHECK (readiness IN ('replace_grafana', 'initializing', 'ready'))",
    )
        .statement()
        .await?;
    Ok(())
}
