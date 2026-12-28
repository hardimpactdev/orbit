//! Each node's own `CLIProxyAPI` client key.
//!
//! `nats_key` is the node identity the key was made for: a node that gets new credentials gets a new router key. A row
//! without a node holds the key of a node that left, until the router has deleted it: deleting the node's record clears its
//! name here. `registered` says that the router accepts the key.
//!
//! `router_url` and `management_key` are null for the router of the present setup. A key at a router the Hub left keeps
//! them, so the Hub can still delete it there.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE ai_router_node_keys (
            id         INTEGER PRIMARY KEY,
            node       TEXT UNIQUE REFERENCES nodes (name) ON DELETE SET NULL,
            nats_key   TEXT NOT NULL,
            router_key TEXT NOT NULL /* Encrypted<String> */,
            registered INTEGER NOT NULL DEFAULT 0 CHECK (registered IN (0, 1)),
            router_url TEXT,
            management_key TEXT /* Encrypted<String> */,
            created_at TEXT NOT NULL,
            CHECK ((router_url IS NULL) = (management_key IS NULL)),
            CHECK (router_url IS NULL OR node IS NULL)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
