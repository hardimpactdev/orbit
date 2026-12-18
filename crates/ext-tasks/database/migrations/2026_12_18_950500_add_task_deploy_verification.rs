use laravel::db::Transaction;

/// Post-merge deployment verification (`task/publish-and-merge`). Additive: a task merged before it has no
/// `merge_commit_sha` and is never verified.
///
/// - `merge_commit_sha`: the commit GitHub's merge created on the default branch, recorded with `merged_at`.
/// - `deployed_at`: when a verified live release containing `merge_commit_sha` settled; cleared by a rollback.
/// - `deploy_commit`: the release commit the outcome is about.
/// - `deploy_release_id`: `gateway_release:<id>` or `deployment:<id>`.
/// - `deploy_outcome`: `verified`, `failed` or `rolled_back`.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE tasks ADD COLUMN merge_commit_sha TEXT",
        "ALTER TABLE tasks ADD COLUMN deployed_at TEXT",
        "ALTER TABLE tasks ADD COLUMN deploy_commit TEXT",
        "ALTER TABLE tasks ADD COLUMN deploy_release_id TEXT",
        "ALTER TABLE tasks ADD COLUMN deploy_outcome TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    tx.query(
        "CREATE INDEX tasks_pending_deploy ON tasks (project_id, merged_at)
         WHERE merged_at IS NOT NULL AND merge_commit_sha IS NOT NULL",
    )
    .statement()
    .await?;
    Ok(())
}
