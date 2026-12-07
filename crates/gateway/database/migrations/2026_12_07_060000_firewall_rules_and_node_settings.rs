//! Operator firewall rules (`firewall_rules`), and the node settings `node:update` keeps: `platform` (`linux` for every
//! node so far; `macos` or `ipados` for an operator device) and `wireguard_public_key`, unique across nodes. Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE nodes ADD COLUMN platform TEXT NOT NULL DEFAULT 'linux'",
        "ALTER TABLE nodes ADD COLUMN wireguard_public_key TEXT",
        "CREATE UNIQUE INDEX nodes_wireguard_public_key ON nodes (wireguard_public_key)",
        "CREATE TABLE firewall_rules (
            id          INTEGER PRIMARY KEY,
            node        TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            action      TEXT NOT NULL,
            port        TEXT NOT NULL,
            protocol    TEXT NOT NULL,
            source      TEXT NOT NULL,
            label       TEXT,
            status      TEXT NOT NULL,
            error_code  TEXT,
            drift       TEXT NOT NULL,
            drift_at    TEXT,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL,
            UNIQUE (node, port, protocol, source)
        )",
        "CREATE INDEX firewall_rules_node ON firewall_rules (node, id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
