use laravel::db::Transaction;

/// Brief versions and brief-review verdicts (`crate::brief_review`). Additive.
///
/// - `task_brief_versions`: immutable snapshots of a top-level task's brief, numbered from 1 per task. A snapshot is
///   the JSON of the task's title, brief, own deliverables and its subtasks' ids, titles, briefs and deliverables in
///   position order. The highest version is the task's current brief.
/// - `task_brief_reviews`: verdicts (`approved` or `changes_requested`) on one exact brief version, with the reviewer
///   who gave them. The latest verdict on the current version is the task's review state; a verdict on an older version
///   authorizes nothing.
///
/// Every top-level task gets version 1 of its brief as it stands ([`BACKFILL`]). A task already in `todo` was queued
/// under the rules before brief review, so its version 1 carries a grandfathered `migrated_legacy_todo` approval and the
/// live queue is not stalled by the deploy; any later edit makes a new version without it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_brief_versions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            version INTEGER NOT NULL CHECK (version >= 1),
            snapshot TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE (task_id, version)
        )",
        "CREATE TABLE task_brief_reviews (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            version INTEGER NOT NULL,
            verdict TEXT NOT NULL CHECK (verdict IN ('approved', 'changes_requested')),
            reviewer TEXT NOT NULL,
            findings TEXT,
            created_at TEXT NOT NULL,
            FOREIGN KEY (task_id, version) REFERENCES task_brief_versions (task_id, version) ON DELETE CASCADE
        )",
        "CREATE INDEX task_brief_reviews_version ON task_brief_reviews (task_id, version, id)",
    ] {
        tx.query(statement).statement().await?;
    }
    for statement in BACKFILL {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

/// Version 1 of every top-level task's brief, and the grandfathered approval of each task already in `todo`. The
/// snapshot expression matches `crate::brief_review`'s, so an unchanged brief makes no new version.
pub(crate) const BACKFILL: [&str; 2] = [
    "INSERT INTO task_brief_versions (task_id, version, snapshot, created_at)
     SELECT t.id, 1,
         json_object(
             'title', t.title,
             'brief', t.brief,
             'deliverables', json(t.deliverables),
             'subtasks', (
                 SELECT json_group_array(json_object(
                     'id', s.id, 'title', s.title, 'brief', s.brief, 'deliverables', json(s.deliverables)))
                 FROM (SELECT id, title, brief, deliverables FROM tasks
                       WHERE parent_id = t.id ORDER BY position, id) s)),
         strftime('%Y-%m-%d %H:%M:%f', 'now') || '+00:00'
     FROM tasks t
     WHERE t.parent_id IS NULL
       AND NOT EXISTS (SELECT 1 FROM task_brief_versions v WHERE v.task_id = t.id)
     ORDER BY t.id",
    "INSERT INTO task_brief_reviews (task_id, version, verdict, reviewer, created_at)
     SELECT t.id, v.version, 'approved', 'migrated_legacy_todo', v.created_at
     FROM tasks t JOIN task_brief_versions v ON v.task_id = t.id AND v.version = 1
     WHERE t.parent_id IS NULL AND t.status = 'todo'
       AND NOT EXISTS (SELECT 1 FROM task_brief_reviews r WHERE r.task_id = t.id)
     ORDER BY t.id",
];
