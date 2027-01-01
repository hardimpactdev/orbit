use laravel::db::Transaction;

/// What a node's Tool Managers say of each installed package, on the `tools` record of its node, manager and package:
///
/// - `managed`: 0 for a package that was only seen. Every record from before is a Tool.
/// - `observed_at`: when the node was last asked for it.
/// - `observation`: the installed versions as JSON (`orbit_proto::packages::Installed`).
///
/// A Hub rolled back to the previous release does not know `managed`. A record that was only seen therefore also has
/// `failed_operation = 'remove'`, which that release never converges, maintains or hands to a Mac.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "ALTER TABLE tools ADD COLUMN managed INTEGER NOT NULL DEFAULT 1 CHECK (managed IN (0, 1))",
        "ALTER TABLE tools ADD COLUMN observed_at TEXT",
        "ALTER TABLE tools ADD COLUMN observation TEXT",
        // A node has a few Tools among thousands of packages.
        "CREATE INDEX tools_managed_by_node ON tools (node, id) WHERE managed = 1",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
