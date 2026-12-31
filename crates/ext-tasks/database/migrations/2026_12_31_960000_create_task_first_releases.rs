use laravel::db::Transaction;

/// The first production release of each merge (`crate::merged`).
///
/// `tasks.merge_time` is when the pull request merged, as GitHub said it. It is null while GitHub did not: `merged_at` is then
/// when Orbit learned of the merge. Merges from before this migration do not tell the two apart, so theirs stays null.
///
/// `task_release_findings` holds what is known of each merge commit whose first release is not decided. A row with `contained`
/// is a production release that has the merge. A row without it says that no production release that finished after `since`
/// and up to `finished_at` has it, the last of which is `release_id`. `since` is the finish of the release before, or how far
/// back the history went. Null means that there was none before.
///
/// `task_first_releases` has the decision, one row for each merge commit of a Project, which never changes, whatever is rolled
/// back or delivered again. `release_id`, `release_commit` and `released_at` are the first release, with the time its deploy
/// finished. They are null when it finished before the merge, so that there is nothing to measure.
///
/// Neither table has a foreign key to a deployment: what they say stays when the deployment history drops it.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

pub(crate) const STATEMENTS: [&str; 3] = [
    "ALTER TABLE tasks ADD COLUMN merge_time TEXT",
    "CREATE TABLE task_release_findings (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        merge_commit_sha TEXT NOT NULL,
        release_id TEXT NOT NULL,
        release_commit TEXT NOT NULL,
        since TEXT,
        finished_at TEXT NOT NULL,
        contained INTEGER NOT NULL CHECK (contained IN (0, 1)),
        PRIMARY KEY (project_id, merge_commit_sha, release_id)
    ) WITHOUT ROWID",
    "CREATE TABLE task_first_releases (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        merge_commit_sha TEXT NOT NULL,
        merged_at TEXT NOT NULL,
        judged_at TEXT NOT NULL,
        release_id TEXT,
        release_commit TEXT,
        released_at TEXT,
        PRIMARY KEY (project_id, merge_commit_sha)
    ) WITHOUT ROWID",
];
