use laravel::db::Transaction;

/// Every revision Orbit published for a task, in order: the first publication, and each correction or conflict round
/// that put a new commit on the pull request. `task_publications` keeps only the latest pull request and stays as it
/// is; this log only grows. `published_at` is when that revision was published.
///
/// Forward only. A task published before this table has one row, its latest (overwritten) revision: the earlier ones
/// were never kept. Its time is the publication's own when it is known, otherwise the task's last update, otherwise its
/// creation, since `task_publications.published_at` stayed null for a publication recorded before that column.
pub(crate) const STATEMENTS: [&str; 3] = [
    "CREATE TABLE task_published_revisions (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        task_id      INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        commit_sha   TEXT NOT NULL,
        pr_number    INTEGER NOT NULL,
        pr_url       TEXT NOT NULL,
        published_at TEXT NOT NULL
    )",
    "CREATE INDEX task_published_revisions_task ON task_published_revisions (task_id, id)",
    "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
     SELECT p.task_id,
            json_extract(p.pull_request, '$.commit'),
            json_extract(p.pull_request, '$.number'),
            json_extract(p.pull_request, '$.url'),
            COALESCE(p.published_at, t.updated_at, t.created_at)
     FROM task_publications p JOIN tasks t ON t.id = p.task_id
     WHERE json_extract(p.pull_request, '$.commit') IS NOT NULL
       AND json_extract(p.pull_request, '$.number') IS NOT NULL
       AND json_extract(p.pull_request, '$.url') IS NOT NULL
     ORDER BY p.task_id",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
