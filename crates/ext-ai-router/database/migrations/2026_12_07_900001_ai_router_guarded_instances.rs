//! Durable cleanup intents for Instance guards. The policies and counters live in NATS KV.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE ai_router_guarded_instances (instance_id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    Ok(())
}
