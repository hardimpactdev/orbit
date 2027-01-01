use laravel::db::Transaction;

/// The IDs of a database server and of a database name what was measured of them, so no later record may have them,
/// as for Routes (`route_ids_once`). `database_ids` keeps the highest one of each that was ever deleted, whatever
/// deleted it, and the inserts in `db::databases` go on after it.
///
/// Additive only: a Hub rolled back to the previous release ignores the table, and its inserts may use an ID again.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE database_ids (server INTEGER NOT NULL, connection INTEGER NOT NULL)",
        "INSERT INTO database_ids (server, connection) VALUES (0, 0)",
        "CREATE TRIGGER database_ids_server_deleted AFTER DELETE ON database_servers BEGIN
            UPDATE database_ids SET server = MAX(server, OLD.id);
        END",
        "CREATE TRIGGER database_ids_connection_deleted AFTER DELETE ON database_connections BEGIN
            UPDATE database_ids SET connection = MAX(connection, OLD.id);
        END",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
