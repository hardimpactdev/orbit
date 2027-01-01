use laravel::db::Transaction;

/// A Route's ID names its requests on every machine that it was on, so no later Route may have it. SQLite gives the highest ID to the
/// next row once its own is deleted: `route_ids` keeps the highest one that was ever deleted, whatever deleted it, and
/// `db::routes::insert` goes on after it.
///
/// Additive only: a Hub rolled back to the previous release ignores the table, and its inserts may use an ID again.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE route_ids (deleted INTEGER NOT NULL)",
        "INSERT INTO route_ids (deleted) VALUES (0)",
        "CREATE TRIGGER route_ids_deleted AFTER DELETE ON routes BEGIN
            UPDATE route_ids SET deleted = MAX(deleted, OLD.id);
        END",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
