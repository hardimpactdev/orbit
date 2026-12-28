use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE IF NOT EXISTS gateway_fleet_rollout (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_rolled_out_gateway_sha TEXT,
    last_rolled_out_agent_sha TEXT,
    latest TEXT
);",
    )
    .statement()
    .await?;
    tx.query("INSERT OR IGNORE INTO gateway_fleet_rollout (id) VALUES (1)")
        .statement()
        .await?;
    Ok(())
}
