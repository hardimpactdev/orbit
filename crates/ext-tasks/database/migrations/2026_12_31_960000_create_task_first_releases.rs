use laravel::db::Transaction;

/// The first production release of each merge (`crate::merged`).
///
/// `tasks.merge_time` is when the pull request merged, as GitHub said it. It is null while GitHub did not: `merged_at` is then
/// when Orbit learned of the merge. Merges from before this migration do not tell the two apart, so theirs stays null.
///
/// `task_first_releases` has a row for each merge commit of a Project that something is known of:
///
/// - `absent_until`: no production release that finished after the merge and up to then has it.
/// - `judged_at`: when the first release was decided. The row never changes after that, whatever is rolled back or delivered
///   again.
/// - `release_id`, `release_commit`, `released_at`: that release, with the time its deploy finished. They stay when the
///   deployment history drops the deploy, so there is no foreign key. Null in a judged row means that it finished before the
///   merge, so there is nothing to measure.
///
/// Additive only: a Hub rolled back to the previous release ignores both.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE tasks ADD COLUMN merge_time TEXT",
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
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
