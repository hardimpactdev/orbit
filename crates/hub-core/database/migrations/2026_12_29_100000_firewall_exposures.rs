use laravel::db::Transaction;

/// What the Hub derives for strict access (`firewall::exposures`), and what it has to remember about it:
///
/// - `nodes.firewall_access`: the access the Hub gives the node. No route changes it yet.
/// - `nodes.firewall_exposures`: the digest of the source sets and exposures in the last numbered snapshot. A legacy
///   snapshot's own digest leaves them out. NULL while the node's agent takes none.
/// - `nodes.firewall_sources`: every address in those source sets, a JSON list.
/// - `firewall_held_paths`: the paths a running Operation opened before it uses them. `consumer_node` NULL is everyone on
///   the zone. They go with the Operation, except those of an unfinished environment.
/// - `instance_unfinished_environments`: the keys an attachment may have written into an Instance's `.env` before it
///   failed. Its paths stay until a later change of the same keys succeeds.
/// - `node_roles_served`: the roles a node has had `active`. A `failed` role is in it when its removal failed, or an
///   install over a running one, so its services may still run. One whose first install failed is not.
/// - `wireguard_address_waits`: a freed WireGuard address and each strict node that may still admit it, with the first
///   revision that leaves it out (NULL until the Hub numbered one). `former_node` had the address and can take it back.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE nodes ADD COLUMN firewall_access TEXT NOT NULL DEFAULT 'legacy'
            CHECK (firewall_access IN ('legacy', 'strict'))",
        "ALTER TABLE nodes ADD COLUMN firewall_exposures TEXT",
        "ALTER TABLE nodes ADD COLUMN firewall_sources TEXT",
        "CREATE TABLE instance_unfinished_environments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            written TEXT /* Encrypted<Value> */ NOT NULL,
            created_at TEXT NOT NULL
        )",
        "CREATE TABLE firewall_held_paths (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
            consumer_node TEXT REFERENCES nodes (id) ON DELETE CASCADE,
            service TEXT NOT NULL,
            zone TEXT NOT NULL,
            port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
            protocol TEXT NOT NULL,
            path TEXT NOT NULL,
            unfinished_id INTEGER REFERENCES instance_unfinished_environments (id) ON DELETE CASCADE
        )",
        "CREATE INDEX firewall_held_paths_operation ON firewall_held_paths (operation_id)",
        "CREATE INDEX firewall_held_paths_unfinished ON firewall_held_paths (unfinished_id)",
        "CREATE TABLE node_roles_served (
            node TEXT NOT NULL,
            role TEXT NOT NULL,
            PRIMARY KEY (node, role),
            FOREIGN KEY (node, role) REFERENCES node_roles (node, role) ON DELETE CASCADE ON UPDATE CASCADE
        )",
        "INSERT INTO node_roles_served (node, role)
         SELECT node, role FROM node_roles r WHERE status IN ('active', 'removing')
             OR status = 'failed' AND EXISTS (
                 SELECT 1 FROM operations o WHERE o.node = r.node AND o.status = 'succeeded'
                 AND (o.kind = 'node.add' OR o.kind IN ('node.role_add', 'node.role_relocate')
                      AND json_extract(o.params, '$.role') = r.role))",
        "CREATE TABLE wireguard_address_waits (
            address TEXT NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
            revision INTEGER,
            former_node TEXT REFERENCES nodes (id) ON DELETE SET NULL,
            PRIMARY KEY (address, node)
        )",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
