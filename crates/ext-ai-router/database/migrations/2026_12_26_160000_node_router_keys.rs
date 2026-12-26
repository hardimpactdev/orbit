//! Each node's own `CLIProxyAPI` client key, and the end of the per-Instance model guards.
//!
//! A row without a node holds the key of a node that left, until the router has deleted it: deleting the node's record
//! clears its name here. `registered` says that the router accepts the key.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE ai_router_node_keys (
            id         INTEGER PRIMARY KEY,
            node       TEXT UNIQUE REFERENCES nodes (name) ON DELETE SET NULL,
            router_key TEXT NOT NULL /* Encrypted<String> */,
            registered INTEGER NOT NULL DEFAULT 0 CHECK (registered IN (0, 1)),
            created_at TEXT NOT NULL
        )",
        "DROP TABLE ai_router_guarded_instances",
        "ALTER TABLE ai_router_instance_credentials DROP COLUMN guarded",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
