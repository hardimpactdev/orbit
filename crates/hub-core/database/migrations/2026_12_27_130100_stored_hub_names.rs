use laravel::db::Transaction;

/// Gives the values the Hub still reads their present names: the Hub commit in the latest fleet rollout (`hub_sha`), the
/// target type of automatic release activities (`hub_release`), and the path of the Hub's own Agent downloads in Tool
/// pins (`/api/v1/hub/agent-assets/`).
///
/// Forward only: an earlier release does not read the rollout.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "UPDATE hub_fleet_rollout
         SET latest = json_remove(json_set(latest, '$.hub_sha', latest ->> '$.gateway_sha'), '$.gateway_sha')
         WHERE json_type(latest, '$.gateway_sha') IS NOT NULL",
        "UPDATE activities SET target_type = 'hub_release' WHERE target_type = 'gateway_release'",
        "UPDATE tools SET release = replace(release, '/api/v1/gateway/agent-assets/', '/api/v1/hub/agent-assets/')
         WHERE instr(release, '/api/v1/gateway/agent-assets/') > 0",
    ] {
        tx.query(statement).statement().await?;
    }
    // The start adds this column after the migrations, so a database from before it has nothing to rename there.
    let confirmed = tx
        .query("SELECT 1 FROM pragma_table_info('tools') WHERE name = 'confirmed_intent'")
        .scalar::<i64>()
        .await?;
    if confirmed.is_some() {
        tx.query(
            "UPDATE tools SET confirmed_intent =
                replace(confirmed_intent, '/api/v1/gateway/agent-assets/', '/api/v1/hub/agent-assets/')
             WHERE instr(confirmed_intent, '/api/v1/gateway/agent-assets/') > 0",
        )
        .statement()
        .await?;
    }
    Ok(())
}
