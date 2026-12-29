use laravel::db::Transaction;

/// What the Hub derives for strict access (`firewall::exposures`), and what it has to remember about it:
///
/// - `nodes.firewall_access`: the access the Hub gives the node. Nothing changes it yet.
/// - `nodes.firewall_exposures`: the digest of the source sets and exposures in the last numbered snapshot. A legacy
///   snapshot's own digest leaves them out. NULL while the node's agent takes none.
/// - `node_roles_served`: the roles a node has had `active`. A `failed` role is in it when its removal failed, or an
///   install over a running one, so its services may still run. One whose first install failed is not. For the roles that
///   are not `active` when this runs, the Operations tell: the last one that says whether the role ran decides.
/// - `websocket_app_targets.listener_node` and `worker_listener_node`: the listener that the Instance's web and worker side
///   were last given. It can be one that no new attachment chooses any more. NULL before a container got one.
/// - `websocket_unresolved_listeners`: the sides whose listener nothing on record tells for certain (`db::listener_history`), or
///   that an order may have changed, with the Operation that sent it. The next change that surely gives the side its access
///   settles it. No node may get strict access before that.
/// - `websocket_unattached_listeners`: the listener that a side surely has while no attachment is on record, because the first
///   one failed after that side took it.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE nodes ADD COLUMN firewall_access TEXT NOT NULL DEFAULT 'legacy'
            CHECK (firewall_access IN ('legacy', 'strict'))",
        "ALTER TABLE nodes ADD COLUMN firewall_exposures TEXT",
        "CREATE TABLE node_roles_served (
            node TEXT NOT NULL,
            role TEXT NOT NULL,
            PRIMARY KEY (node, role),
            FOREIGN KEY (node, role) REFERENCES node_roles (node, role) ON DELETE CASCADE ON UPDATE CASCADE
        )",
        // An install that succeeded, a converge that left the role in order on this node, a removal that says the role was
        // `active` before it, and a relocation to the node leave it there. A removal that succeeded and a relocation from the
        // node take it away. A role that is being removed ran before, unless all that is on record is an install that failed.
        //
        // A converge of one node or of many names each node's outcome in `nodes`, by the name it had, also when another node
        // failed. A role is in `roles` when it was converged, and in `unchanged` when it was in order already.
        "INSERT INTO node_roles_served (node, role)
         SELECT r.node, r.role FROM node_roles r JOIN nodes n ON n.id = r.node
         WHERE r.status = 'active' OR COALESCE((
             SELECT CASE o.kind
                 WHEN 'node.role_remove' THEN o.status <> 'succeeded'
                 WHEN 'node.converge' THEN 1
                 ELSE o.node = r.node END
             FROM operations o
             WHERE o.status = 'succeeded' AND o.kind = 'node.add' AND o.node = r.node
                   AND EXISTS (SELECT 1 FROM json_each(o.params, '$.roles') j WHERE j.value = r.role)
                OR o.kind = 'node.converge' AND julianday(o.created_at) >= julianday(n.created_at) AND EXISTS (
                   SELECT 1 FROM json_each(CASE WHEN json_valid(o.result) THEN o.result ELSE '{}' END, '$.nodes') e
                   WHERE e.key = n.name AND e.type = 'object' AND (
                       json_extract(e.value, '$.roles.\"' || r.role || '\".status') IN ('converged', 'unchanged')
                       OR EXISTS (SELECT 1 FROM json_each(e.value, '$.unchanged') u WHERE u.value = 'role:' || r.role)))
                OR json_extract(o.params, '$.role') = r.role AND (
                   o.status = 'succeeded' AND o.kind = 'node.role_add' AND o.node = r.node
                   OR o.status = 'succeeded' AND o.kind = 'node.role_relocate'
                      AND (o.node = r.node OR json_extract(o.params, '$.from') IN (r.node, n.name))
                   OR o.kind = 'node.role_remove' AND o.node = r.node
                      AND (o.status = 'succeeded' OR json_extract(o.params, '$.previous') = 'active'))
             ORDER BY julianday(o.created_at) DESC, o.rowid DESC LIMIT 1),
             r.status = 'removing' AND NOT EXISTS (
                 SELECT 1 FROM operations o WHERE o.node = r.node AND o.status <> 'succeeded' AND (
                     o.kind = 'node.role_add' AND json_extract(o.params, '$.role') = r.role
                     OR o.kind = 'node.add'
                        AND EXISTS (SELECT 1 FROM json_each(o.params, '$.roles') j WHERE j.value = r.role))))",
        "ALTER TABLE websocket_app_targets ADD COLUMN listener_node TEXT REFERENCES nodes (id) ON DELETE SET NULL",
        "ALTER TABLE websocket_app_targets ADD COLUMN worker_listener_node TEXT REFERENCES nodes (id) ON DELETE SET NULL",
        "CREATE TABLE websocket_unresolved_listeners (
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            side TEXT NOT NULL CHECK (side IN ('web', 'worker')),
            operation_id TEXT,
            PRIMARY KEY (instance_id, side)
        )",
        "CREATE TABLE websocket_unattached_listeners (
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            side TEXT NOT NULL CHECK (side IN ('web', 'worker')),
            listener_node TEXT NOT NULL REFERENCES nodes (id) ON DELETE CASCADE,
            PRIMARY KEY (instance_id, side)
        )",
    ] {
        tx.query(sql).statement().await?;
    }
    crate::db::listener_history::recover(tx).await
}
