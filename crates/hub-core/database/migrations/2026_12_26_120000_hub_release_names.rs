use laravel::db::Transaction;

/// Names the Hub's release records after the Hub: `hub_releases`, `hub_release_automation` and `hub_fleet_rollout`
/// (`last_rolled_out_hub_sha`), `github_app_registration.hub_url`, the Scale Set records' `agent_cleanup_verified`, the
/// Operation kind and idempotency scope `hub.release`, the idempotency caller `hub` and the audit commands `hub:*`
/// (`db::hub_names`).
///
/// Forward only, and not additive: an earlier release does not find these records. A Hub that a release starts runs this
/// once the updater has verified it, and undoes it when it then does not start (`gateway_release::candidate`). A later
/// release refuses to go back to an earlier one without `restore_database`, which gives it a database it knows.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // A database from before the release records gets them here, as every start before this release made them.
    crate::app::schema_migration::ensure_gateway_release_records(tx).await?;
    crate::db::hub_names::migrate(tx).await
}
