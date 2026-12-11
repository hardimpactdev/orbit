//! Conn Server ports a transfer holds on a node outside `conn_environments`: the destination's port from admission until
//! the records move, then the source's port until the transfer settles.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE conn_port_reservations (
            node TEXT NOT NULL,
            port INTEGER NOT NULL,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (node, port)
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX conn_port_reservations_instance ON conn_port_reservations (instance_id)",
    )
    .statement()
    .await?;
    Ok(())
}
