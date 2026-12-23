use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_project_settings (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            auto_merge TEXT NOT NULL DEFAULT 'off' CHECK (auto_merge IN ('on', 'off')),
            maintenance TEXT NOT NULL DEFAULT 'off' CHECK (maintenance IN ('on', 'off'))
        )",
    )
    .statement()
    .await?;
    Ok(())
}
