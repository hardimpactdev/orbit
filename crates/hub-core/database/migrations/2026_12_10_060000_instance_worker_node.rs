use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE instances ADD COLUMN worker_node TEXT REFERENCES nodes (name)",
        "DROP TRIGGER IF EXISTS nodes_delete_instances",
        "DROP TRIGGER IF EXISTS instances_insert_removing_node",
        "DROP TRIGGER IF EXISTS instances_update_removing_node",
        "CREATE TRIGGER nodes_delete_instances BEFORE DELETE ON nodes
            WHEN EXISTS (SELECT 1 FROM instances WHERE node = OLD.name OR worker_node = OLD.name)
            BEGIN SELECT RAISE(ABORT, 'node.has_instances'); END",
        "CREATE TRIGGER instances_insert_removing_node BEFORE INSERT ON instances
            WHEN EXISTS (
                SELECT 1 FROM node_removals
                WHERE node = NEW.node OR (NEW.worker_node IS NOT NULL AND node = NEW.worker_node)
            )
            BEGIN SELECT RAISE(ABORT, 'node.removing'); END",
        "CREATE TRIGGER instances_update_removing_node BEFORE UPDATE OF node, worker_node ON instances
            WHEN EXISTS (
                SELECT 1 FROM node_removals
                WHERE node = NEW.node OR (NEW.worker_node IS NOT NULL AND node = NEW.worker_node)
            )
            BEGIN SELECT RAISE(ABORT, 'node.removing'); END",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
