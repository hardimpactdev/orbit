//! The public keys of each node: `nats_key`, the nkey node add issued it (the Gateway keeps only
//! the public half; the seed is shown once and never stored), and `seal_key`, the X25519 key the
//! node's first heartbeat reported, which every order's params are sealed to. Both are public keys,
//! not secrets.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN nats_key TEXT")
        .statement()
        .await?;
    tx.query("ALTER TABLE nodes ADD COLUMN seal_key TEXT")
        .statement()
        .await?;
    tx.query("CREATE UNIQUE INDEX nodes_nats_key ON nodes (nats_key)")
        .statement()
        .await?;
    Ok(())
}
