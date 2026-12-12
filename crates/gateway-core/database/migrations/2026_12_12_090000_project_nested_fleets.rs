use laravel::db::Transaction;

/// A nested-fleet Project's fleet (`orbit_proto::nested_fleet::NestedFleet` as JSON), one row per such Project.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE project_nested_fleets (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            fleet TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
