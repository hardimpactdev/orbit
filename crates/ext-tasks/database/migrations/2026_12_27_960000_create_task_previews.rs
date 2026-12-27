use laravel::db::Transaction;

/// What was seen of the running app for each checked delivery of an automated Linux task. Additive: a revision from
/// before these tables has no row and reads as not verified, never as seen.
///
/// - `task_previews`: one result per task, delivery handoff and commit. `handoff_id` is null on a head that GitHub's own
///   base update made, which has no delivery. `base_sha` is the pinned start of the classified diff, null while the
///   diff is unknown. `affected` counts the changed web files and `paths` lists the first of them.
/// - `task_preview_views`: the captured views, in order. `png` holds the screenshot, outside the receipt. It lives and
///   dies with the result, and goes when the task is archived or long ended.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_previews (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            handoff_id INTEGER REFERENCES task_handoffs (id) ON DELETE CASCADE,
            commit_sha TEXT NOT NULL,
            base_sha TEXT,
            state TEXT NOT NULL CHECK (state IN ('verified', 'unverified', 'infra_unavailable', 'not_applicable')),
            detail TEXT NOT NULL,
            affected INTEGER,
            paths TEXT NOT NULL DEFAULT '[]',
            created_at TEXT NOT NULL,
            UNIQUE (task_id, handoff_id, commit_sha)
        )",
        "CREATE INDEX task_previews_commit ON task_previews (task_id, commit_sha)",
        "CREATE TABLE task_preview_views (
            preview_id INTEGER NOT NULL REFERENCES task_previews (id) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            view TEXT NOT NULL,
            action TEXT NOT NULL,
            sha256 TEXT,
            width INTEGER,
            height INTEGER,
            png BLOB,
            PRIMARY KEY (preview_id, position)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
