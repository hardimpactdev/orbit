use laravel::db::Transaction;

/// `tasks.external_touch`: `1` once a person, not a bot, changed the task's open pull request on GitHub: converted it
/// to a draft, marked it ready for review, added it to the merge queue, reopened it, or removed it from the queue. The
/// task is then not touchless (`GET /api/v1/task-insights`). Apart from `external_commit`, so a first pass still only
/// asks about outside commits. Additive: an existing task was not touched.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tasks ADD COLUMN external_touch INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    Ok(())
}
