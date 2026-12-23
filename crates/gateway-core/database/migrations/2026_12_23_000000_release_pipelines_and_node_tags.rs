use laravel::db::Transaction;

/// Adds the generic `release_pipelines` config table and JSON `nodes.tags` column for capability-
/// and tag-based signing, iOS delivery, and macOS app rollout selection.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE release_pipelines (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL CHECK(kind IN ('macos_app', 'macos_binary', 'macos_chromium', 'ios_device')),
            enabled INTEGER NOT NULL DEFAULT 1,
            repository TEXT NOT NULL,
            config_json TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE INDEX idx_release_pipelines_repo_enabled
            ON release_pipelines (repository, enabled)",
        "ALTER TABLE nodes ADD COLUMN tags TEXT NOT NULL DEFAULT '[]'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
