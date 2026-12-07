//! Two Activity and event fixes.
//!
//! - Activity input never holds SQL, step commands or schedule commands and specs (they can carry credentials, and the
//!   records themselves keep them encrypted). Rows recorded before that rule lose those fields here; a
//!   `database:query` or `env:update` row loses its whole input, as the recorder now stores none for them.
//! - A node rename sends `node.deleted` for the old name before `node.updated` for the new one, so a client keyed by
//!   name drops the old record instead of keeping it.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let statements = [
        "UPDATE activities SET properties = json_remove(properties, '$.input')
         WHERE command IN ('database:query', 'env:update') AND json_valid(properties)",
        "UPDATE activities
         SET properties = json_remove(properties, '$.input.sql', '$.input.command', '$.input.spec', '$.input.script')
         WHERE json_valid(properties) AND json_type(properties, '$.input') = 'object'",
        "DROP TRIGGER record_node_updated",
        // One trigger, so the deletion of the old name always comes first.
        "CREATE TRIGGER record_node_updated AFTER UPDATE ON nodes
        WHEN NEW.name IS NOT OLD.name OR NEW.host IS NOT OLD.host OR NEW.version IS NOT OLD.version
            OR NEW.nats_key IS NOT OLD.nats_key OR NEW.seal_key IS NOT OLD.seal_key
            OR NEW.platform IS NOT OLD.platform OR NEW.wireguard_public_key IS NOT OLD.wireguard_public_key
        BEGIN
            INSERT INTO record_events (type, record_id, snapshot)
            SELECT 'node.deleted', OLD.name, json_object('name', OLD.name) WHERE NEW.name IS NOT OLD.name;
            INSERT INTO record_events (type, record_id) VALUES ('node.updated', NEW.name);
        END",
    ];
    for statement in statements {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
