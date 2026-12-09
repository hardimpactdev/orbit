use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE conn_node_environments (
            node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            environment_id TEXT NOT NULL UNIQUE,
            label TEXT NOT NULL,
            url TEXT NOT NULL,
            admin_session TEXT /* Encrypted<String> */ NOT NULL,
            admin_session_expires_at TEXT,
            is_primary_agent INTEGER NOT NULL DEFAULT 0 CHECK (is_primary_agent IN (0, 1)),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE conn_node_held_sessions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            node TEXT NOT NULL REFERENCES conn_node_environments (node) ON DELETE CASCADE,
            consumer TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            label TEXT NOT NULL UNIQUE,
            status TEXT NOT NULL CHECK (status IN ('issuing', 'held', 'revoking')),
            session_id TEXT,
            token TEXT /* Encrypted<String> */,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE UNIQUE INDEX conn_node_held_sessions_open
         ON conn_node_held_sessions (node, consumer)
         WHERE status IN ('issuing', 'held')",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX conn_node_held_sessions_revoking
         ON conn_node_held_sessions (consumer, node)
         WHERE status = 'revoking'",
    )
    .statement()
    .await?;
    Ok(())
}
