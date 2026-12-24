use laravel::db::Transaction;

/// A null node selects the fleet setting. Older Hubs can ignore the table.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE tool_preferences (
            platform TEXT NOT NULL CHECK (platform IN ('macos', 'linux')),
            node TEXT REFERENCES nodes(name) ON DELETE CASCADE ON UPDATE CASCADE,
            preferences TEXT NOT NULL
        )",
    ).statement().await?;
    tx.query("CREATE UNIQUE INDEX tool_preferences_scope ON tool_preferences(platform, ifnull(node, ''))")
        .statement().await?;
    Ok(())
}
