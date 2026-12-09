use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_project_observations (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            repository TEXT NOT NULL,
            branch TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            inventory TEXT NOT NULL,
            pending_updates TEXT NOT NULL,
            pending_advisories TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
