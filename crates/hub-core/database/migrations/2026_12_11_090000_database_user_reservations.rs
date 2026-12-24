use laravel::db::Transaction;

/// One row per login a database user create claimed on a server: the login belongs to that connection from admission on,
/// also while the node's answer is unknown. Recorded users already own their login, so they are backfilled.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE database_user_reservations (
            server_id INTEGER NOT NULL REFERENCES database_servers (id) ON DELETE CASCADE,
            username TEXT NOT NULL,
            connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (server_id, username)
        )",
        "CREATE INDEX database_user_reservations_connection ON database_user_reservations (connection_id)",
        "INSERT OR IGNORE INTO database_user_reservations (server_id, username, connection_id, created_at)
         SELECT c.server_id, u.username, u.connection_id, u.created_at
         FROM database_users u JOIN database_connections c ON c.id = u.connection_id
         ORDER BY u.created_at",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
