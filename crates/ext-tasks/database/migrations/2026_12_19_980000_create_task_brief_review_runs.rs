use laravel::db::Transaction;

/// Automatic brief review runs of requested Backlog starts (`crate::brief_review::auto`). Additive.
///
/// `task_brief_review_runs` holds at most one run per brief version, so a version is reviewed once however often its
/// review is triggered. `state` is `running` while the reviewer model is asked, `reviewed` once its verdict is stored,
/// `failed` when the model call failed, timed out or answered no valid verdict, `unsupported` when the reviewer role's
/// selection cannot run on the Gateway (no model call was made; a later trigger checks again), and `stale` when the
/// brief, its start request or its status changed before the verdict was stored. `owner` is the Gateway process that
/// claimed a `running` run, so a restart takes over a run its predecessor never finished. A run goes with its version.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE task_brief_review_runs (
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            version INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('running', 'reviewed', 'failed', 'unsupported', 'stale')),
            owner TEXT NOT NULL,
            provider TEXT,
            model TEXT,
            code TEXT,
            message TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (task_id, version),
            FOREIGN KEY (task_id, version) REFERENCES task_brief_versions (task_id, version) ON DELETE CASCADE
        )",
    )
    .statement()
    .await?;
    Ok(())
}
