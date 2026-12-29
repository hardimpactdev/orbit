use laravel::db::Transaction;

/// What the Hub derives for strict access (`firewall::exposures`), and what it has to remember about it:
///
/// - `nodes.firewall_access`: the access the Hub gives the node. Nothing changes it yet.
/// - `nodes.firewall_exposures`: the digest of the source sets and exposures in the last numbered snapshot. A legacy
///   snapshot's own digest leaves them out. It follows the revision it is of, so a number that an earlier release gave since
///   has none. NULL while the node's agent takes none.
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
/// - `operations.listeners_kept`: whether the Hub that ran the Operation keeps all of this (`db::kept_access`). 0 for one that an
///   earlier release recorded, 1 once this one recorded it, 2 once this one also finished it. A start that takes in what an
///   earlier release did notes 3, or 4 for one that this release recorded.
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
        "ALTER TABLE operations ADD COLUMN listeners_kept INTEGER NOT NULL DEFAULT 0",
    ] {
        tx.query(sql).statement().await?;
    }
    crate::db::kept_access::begin(tx).await
}
