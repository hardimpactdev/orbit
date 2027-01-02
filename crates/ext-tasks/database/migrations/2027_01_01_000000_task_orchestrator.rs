use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE task_orchestrator (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        environment_id TEXT NOT NULL,
        provider TEXT NOT NULL,
        model TEXT NOT NULL,
        effort TEXT,
        updated_at TEXT NOT NULL
    )").statement().await?;
    tx.query("CREATE TABLE task_owner_spawns (
        task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
        environment_id TEXT NOT NULL,
        request_id TEXT NOT NULL,
        created_at TEXT NOT NULL
    )").statement().await?;
    Ok(())
}
