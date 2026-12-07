//! The cluster family: Clusters and their member nodes, the Orbit root CA the Gateway signs node certificates with,
//! the certificates it signed for each node, and the node addresses the Cluster Router and private DNS use (`lan_ip`,
//! `wireguard_ip`). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE nodes ADD COLUMN lan_ip TEXT",
        "ALTER TABLE nodes ADD COLUMN wireguard_ip TEXT",
        "CREATE UNIQUE INDEX nodes_wireguard_ip ON nodes (wireguard_ip)",
        // One row: the root certificate and its private key, encrypted with APP_KEY.
        "CREATE TABLE certificate_authority (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            certificate TEXT NOT NULL,
            private_key TEXT NOT NULL,
            sha256      TEXT NOT NULL,
            created_at  TEXT NOT NULL
        )",
        "CREATE TABLE clusters (
            id                 INTEGER PRIMARY KEY,
            name               TEXT NOT NULL UNIQUE,
            tld                TEXT UNIQUE,
            state              TEXT NOT NULL DEFAULT 'inactive',
            router             TEXT REFERENCES nodes (name) ON DELETE SET NULL,
            router_status      TEXT,
            retiring_router    TEXT REFERENCES nodes (name) ON DELETE SET NULL,
            old_orbit_upstream TEXT,
            transition         TEXT,
            created_at         TEXT NOT NULL,
            updated_at         TEXT NOT NULL
        )",
        // A node belongs to at most one Cluster.
        "CREATE TABLE cluster_nodes (
            node       TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            cluster_id INTEGER NOT NULL REFERENCES clusters (id),
            created_at TEXT NOT NULL
        )",
        "CREATE INDEX cluster_nodes_cluster ON cluster_nodes (cluster_id, node)",
        // Certificates are public; the key stays on the node that made it.
        "CREATE TABLE node_certificates (
            node        TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            domain      TEXT NOT NULL,
            certificate TEXT NOT NULL,
            not_after   TEXT NOT NULL,
            created_at  TEXT NOT NULL,
            PRIMARY KEY (node, domain)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
