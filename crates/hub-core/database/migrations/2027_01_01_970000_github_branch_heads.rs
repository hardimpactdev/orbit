use laravel::db::Transaction;

/// The commit that the default branch of each Project of the GitHub App is at, as GitHub told last. Nothing is known at first.
/// `pushed_at` is GitHub's time of the last push to the repository, in seconds.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE github_branch_heads (
            repository TEXT NOT NULL COLLATE NOCASE,
            branch TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            pushed_at INTEGER NOT NULL,
            PRIMARY KEY (repository, branch)
        ) WITHOUT ROWID",
    )
    .statement()
    .await?;
    Ok(())
}
