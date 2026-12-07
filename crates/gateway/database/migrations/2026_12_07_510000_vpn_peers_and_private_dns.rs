//! The vpn records: each node's WireGuard address, the hub's settings (one row), the hub peers that are no Omega node
//! yet (imported from the old Gateway), the private DNS records the import brought, and the Cluster Router answers the
//! cluster family switches. Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE nodes ADD COLUMN wireguard_ip TEXT",
        "CREATE UNIQUE INDEX nodes_wireguard_ip ON nodes (wireguard_ip)",
        // The hub: its address with the VPN prefix (`10.44.0.1/24`), port, public endpoint (null: the hub node's host
        // with the port), the VPN domain, and the vpn node. The hub's public key is that node's `wireguard_public_key`.
        "CREATE TABLE vpn (
            id               INTEGER PRIMARY KEY CHECK (id = 1),
            address          TEXT NOT NULL,
            listen_port      INTEGER NOT NULL,
            endpoint         TEXT,
            domain           TEXT NOT NULL,
            hub_node         TEXT,
            imported_domains TEXT NOT NULL DEFAULT '[]',
            zone_digest      TEXT,
            converged_at     TEXT,
            updated_at       TEXT NOT NULL
        )",
        "INSERT INTO vpn (id, address, listen_port, domain, updated_at)
            VALUES (1, '10.44.0.1/24', 51820, 'orbit', strftime('%Y-%m-%d %H:%M:%f+00:00', 'now'))",
        // A hub peer Omega does not manage yet: a node of the old Gateway. A node add with the same name takes it over.
        "CREATE TABLE vpn_peers (
            name       TEXT PRIMARY KEY,
            address    TEXT NOT NULL UNIQUE,
            public_key TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL
        )",
        // Imported private DNS answers: `record` (exact name) or `suffix` (a TLD and everything below it). `requester`
        // is empty for every requester, or the node or peer name an override answers.
        "CREATE TABLE private_dns_records (
            id        INTEGER PRIMARY KEY,
            kind      TEXT NOT NULL CHECK (kind IN ('record', 'suffix')),
            name      TEXT NOT NULL,
            address   TEXT NOT NULL,
            requester TEXT NOT NULL DEFAULT '',
            UNIQUE (kind, name, requester)
        )",
        // A Cluster's names answered by its Router: the TLD (a suffix), Route domains outside it, the Router's
        // WireGuard address for everyone, and its LAN address for the listed members.
        "CREATE TABLE vpn_cluster_answers (
            cluster_id     INTEGER PRIMARY KEY,
            tld            TEXT,
            names          TEXT NOT NULL,
            router_address TEXT NOT NULL,
            router_lan     TEXT,
            lan_members    TEXT NOT NULL,
            updated_at     TEXT NOT NULL
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
