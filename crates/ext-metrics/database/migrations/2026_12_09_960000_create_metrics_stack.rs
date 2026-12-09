use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE metrics_credentials (
            id        INTEGER PRIMARY KEY CHECK (id = 1),
            username  TEXT NOT NULL /* Encrypted<String> */,
            password  TEXT NOT NULL /* Encrypted<String> */
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE metrics_stack (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            node        TEXT NOT NULL,
            domain      TEXT NOT NULL,
            deployment  TEXT NOT NULL,
            route_id    INTEGER
        )",
    )
    .statement()
    .await?;
    Ok(())
}
