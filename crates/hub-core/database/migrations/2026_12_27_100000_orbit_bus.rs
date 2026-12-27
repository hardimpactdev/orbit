use laravel::db::Transaction;

/// The message bus takes the place of the NATS broker.
///
/// - `nodes.bus_certified_at` says when a node last got the certificate it connects with (`db::bus_access`).
/// - The node that held the `nats` role holds `bus` now, whatever its status, and it is `active` on one node at most. The Hub
///   finds the bus by this row.
/// - A node's key is `nodes.node_key`. It is the key the node has: the nodes keep their files.
/// - What the Hub recorded about the broker goes. The bus keeps nothing, so nothing is carried over.
///
/// A release from before this one cannot run on the result: it needs its broker, which is gone.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        crate::db::bus_access::ADD_COLUMN,
        "DROP INDEX node_roles_single_nats",
        "UPDATE node_roles SET role = 'bus' WHERE role = 'nats'",
        "CREATE UNIQUE INDEX node_roles_single_bus ON node_roles (role) WHERE role = 'bus' AND status = 'active'",
        "ALTER TABLE nodes RENAME COLUMN nats_key TO node_key",
        "DROP TABLE hub_broker_handoff",
        "DROP TABLE hub_broker_settings",
        "DROP TABLE hub_nats_user",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
