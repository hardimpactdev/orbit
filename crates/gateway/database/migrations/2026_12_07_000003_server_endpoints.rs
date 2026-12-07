//! Where Instances reach the servers made for them, and the admin password of each database server.
//!
//! - `database_servers`: `root_password` (encrypted with `APP_KEY`; the server's first start and admin login use it, as
//!   Orbit keeps it), `address` (the node's private address the server publishes on) and `bridge_address` (the
//!   Instance bridge's address it also publishes on, when its node has the bridge).
//! - `websocket_nodes`: each websocket node's applied registry revision and Reverb's listener for Instances: its
//!   addresses and the root certificate of the authority that signed it.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE database_servers ADD COLUMN root_password TEXT",
        "ALTER TABLE database_servers ADD COLUMN address TEXT",
        "ALTER TABLE database_servers ADD COLUMN bridge_address TEXT",
        "CREATE TABLE websocket_nodes (
        node           TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        epoch          TEXT NOT NULL,
        revision       INTEGER NOT NULL,
        address        TEXT NOT NULL,
        bridge_address TEXT,
        certificate    TEXT NOT NULL,
        applied_at     TEXT NOT NULL
    )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
