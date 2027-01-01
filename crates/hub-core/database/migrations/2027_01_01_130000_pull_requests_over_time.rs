use laravel::db::Transaction;

/// What `insights:pull-requests` needs to tell a number from one that nobody could know.
///
/// - `pr_sources.connected_at`: since when the Hub reads this repository for the Project without a break. What ended before that is
///   only known in part, as the first sync stores every open pull request and the last 30 that ended. NULL while the Project reads
///   its source in another way: the next read starts again.
/// - `pr_sources.withheld`: whether GitHub left pull requests out of a full sync since the last complete one.
/// - `pr_unread`: why nothing is stored of a Project's repository, with the last time that it was read completely. Either GitHub ended
///   the access, which purged it, or a rate limit met the first read. The next read that GitHub answers removes the row.
/// - `pr_source_names`: which repository GitHub had under a name, since the read that first found it there. A task keeps the link that
///   its pull request had when it was published. GitHub can have renamed the repository since, and given its name to another.
///
/// Nobody recorded since when the existing sources are read, and neither the age of a Project nor what GitHub says of its pull
/// requests tells. The oldest read that a stored row still has does: the Hub read the repository then. It can have begun before, and
/// then numbers are missing that could have been known, but none is made up. Without a row it is the last read of the source.
///
/// A source can be left from a repository that its Project no longer has. It goes, unless it has the name of the present one, or was
/// read completely since the Project last changed: GitHub then answered for the present one under a new name.
///
/// A pull request that no sync read again after a rename still has the former name of its repository.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "DELETE FROM pr_sources WHERE NOT EXISTS (
             SELECT 1 FROM projects p WHERE p.id = pr_sources.project_id
               AND ('github.com/' || pr_sources.repository = p.repository_identity COLLATE NOCASE
                    OR (p.source_access = 'github_app' AND pr_sources.last_reconciled_at > p.updated_at))
         )",
        // No foreign key takes them along while a migration runs.
        "DELETE FROM pull_requests WHERE project_id NOT IN (SELECT project_id FROM pr_sources)",
        "ALTER TABLE pr_sources ADD COLUMN connected_at TEXT",
        "ALTER TABLE pr_sources ADD COLUMN withheld INTEGER NOT NULL DEFAULT 0",
        "UPDATE pr_sources SET connected_at = coalesce(
             (SELECT min(q.synced_at) FROM pull_requests q
              WHERE q.project_id = pr_sources.project_id AND q.repository_id = pr_sources.repository_id),
             updated_at
         )",
        "CREATE TABLE pr_unread (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            state TEXT NOT NULL CHECK (state IN ('refused', 'rate_limited')),
            last_reconciled_at TEXT
        )",
        "CREATE TABLE pr_source_names (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            name TEXT NOT NULL COLLATE NOCASE,
            since TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            PRIMARY KEY (project_id, name, since)
        ) WITHOUT ROWID",
        "INSERT INTO pr_source_names (project_id, name, since, repository_id)
         SELECT s.project_id, n.name, s.connected_at, s.repository_id FROM pr_sources s
         JOIN (SELECT project_id, repository_id, repository AS name FROM pr_sources
               UNION SELECT project_id, repository_id, repository FROM pull_requests
               UNION SELECT s.project_id, s.repository_id, substr(p.repository_identity, 12)
                     FROM pr_sources s JOIN projects p ON p.id = s.project_id) n
           ON n.project_id = s.project_id AND n.repository_id = s.repository_id
         WHERE s.repository_id > 0
         ON CONFLICT DO NOTHING",
        "CREATE INDEX pull_requests_opened ON pull_requests (project_id, created_at)",
        "CREATE INDEX pull_requests_ended
         ON pull_requests (project_id, coalesce(merged_at, closed_at, updated_at))
         WHERE state <> 'open'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
