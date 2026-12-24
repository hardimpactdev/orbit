use laravel::db::Transaction;

/// Nested fleets: a Project's fleet setting (`orbit_proto::nested_fleet::NestedFleet` as JSON), the Instances that are
/// nested (a staged default candidate among them), and the default a promotion replaced, kept for a rollback.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE project_nested_fleets (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            fleet TEXT NOT NULL
        )",
        "CREATE TABLE instance_nested (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            candidate INTEGER NOT NULL DEFAULT 0 CHECK (candidate IN (0, 1))
        )",
        "CREATE TABLE project_previous_defaults (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
