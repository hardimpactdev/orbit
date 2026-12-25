use laravel::db::Transaction;

/// The WebSocket app Orbit keeps for its own control plane is called `hub` ([`crate::db::websockets::HUB_APP`]); it was
/// `gateway`. It is never published to the registry, so a Project app that already has the name would silently stop
/// answering. The migration stops then and says so.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let claimed = tx
        .query("SELECT 1 FROM websocket_apps WHERE name = 'hub'")
        .select_one()
        .await?
        .is_some();
    if claimed {
        return Err(laravel::Error::msg(
            "the WebSocket app name hub now belongs to Orbit, but a Project app already has it; replace that app by one \
             with another name before starting this release",
        ));
    }
    tx.query("UPDATE websocket_apps SET name = 'hub' WHERE name = 'gateway'")
        .update()
        .await?;
    Ok(())
}
