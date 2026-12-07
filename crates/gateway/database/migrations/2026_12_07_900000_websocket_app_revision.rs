//! `websocket_apps.revision`: the registry revision of the app's last change (create or rotate). A websocket node
//! serves the app as it is stored once it confirmed this revision or a later one of the same epoch, so an Instance only
//! attaches through such a node. Existing apps take the current revision. Only an addition.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE websocket_apps ADD COLUMN revision INTEGER NOT NULL DEFAULT 0",
        "UPDATE websocket_apps SET revision = (SELECT revision FROM websocket_registry WHERE id = 1)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
