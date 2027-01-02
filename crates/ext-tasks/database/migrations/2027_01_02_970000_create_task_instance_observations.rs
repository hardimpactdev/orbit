use laravel::db::Transaction;

/// The dependency inventory of each production Instance and each Project's default, as its last successful deployment left it. An
/// earlier release neither reads nor writes it. What a Project has stays in `task_project_observations`.
///
/// - `deployment_id` is the last deployment or rollback that succeeded, and `deployed_commit` its commit, if that is known. An ID only
///   grows, so what comes in of an earlier one is late, whatever its commit.
/// - `next_at` is when its inventory is read, `attempts` how often that began, and `last_error` the code of the last failure. Without
///   `next_at` nothing is to be done: it is recorded, or no attempt is left.
/// - `inventory` has the lockfiles and packages of `observed_deployment_id`, read at `observed_at`. It is stale while that is not
///   `deployment_id`, and `NULL` until the first one is read.
/// - `observed` is, as JSON, the commit and release that were read and what is installed. It is `NULL` when the agent does not tell.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_instance_observations (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            deployment_id INTEGER NOT NULL,
            deployed_commit TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            next_at TEXT,
            last_error TEXT,
            observed_deployment_id INTEGER,
            observed_at TEXT,
            observed TEXT,
            inventory TEXT
        )",
    )
    .statement()
    .await?;
    Ok(())
}
