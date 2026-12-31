use laravel::db::Transaction;

/// The first production release of each merge (`crate::merged`), one row for each merge commit of a Project:
///
/// - `absent_until`: no production release that finished up to then has the merge. Null while that is not known of any.
/// - `judged_at`: when the first release was decided. The row never changes after that, whatever is rolled back or delivered
///   again.
/// - `release_id`, `release_commit`, `released_at`: that release, with the time its deploy finished. They stay when the
///   deployment history drops the deploy, so there is no foreign key. Null in a judged row means that the first release is
///   not known.
///
/// A merge that a release already verified, failed or rolled back has its first release in the past, where nobody recorded it.
///
/// Additive only: a Hub rolled back to the previous release ignores the table.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

pub(crate) const STATEMENTS: [&str; 2] = [
    "CREATE TABLE task_first_releases (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        merge_commit_sha TEXT NOT NULL,
        merged_at TEXT NOT NULL,
        absent_until TEXT,
        judged_at TEXT,
        release_id TEXT,
        release_commit TEXT,
        released_at TEXT,
        PRIMARY KEY (project_id, merge_commit_sha)
    ) WITHOUT ROWID",
    "INSERT OR IGNORE INTO task_first_releases (project_id, merge_commit_sha, merged_at, judged_at)
     SELECT project_id, merge_commit_sha, merged_at, strftime('%Y-%m-%d %H:%M:%f+00:00', 'now') FROM tasks
     WHERE parent_id IS NULL AND merged_at IS NOT NULL AND merge_commit_sha IS NOT NULL AND deploy_outcome IS NOT NULL",
];
