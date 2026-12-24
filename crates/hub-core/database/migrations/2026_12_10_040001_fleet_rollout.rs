use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(crate::app::CREATE_FLEET_ROLLOUT)
        .statement()
        .await?;
    tx.query("INSERT OR IGNORE INTO gateway_fleet_rollout (id) VALUES (1)")
        .statement()
        .await?;
    Ok(())
}
