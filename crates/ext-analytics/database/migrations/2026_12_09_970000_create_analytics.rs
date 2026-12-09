use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE analytics_credentials (
            id       INTEGER PRIMARY KEY CHECK (id = 1),
            api_key  TEXT NOT NULL /* Encrypted<String> */
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE analytics_stack (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            node        TEXT NOT NULL,
            domain      TEXT NOT NULL,
            deployment  TEXT NOT NULL,
            route_id    INTEGER
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE analytics_runtime (
            node                 TEXT PRIMARY KEY NOT NULL,
            version              TEXT NOT NULL,
            image                TEXT NOT NULL,
            secret_key_base      TEXT NOT NULL /* Encrypted<String> */,
            postgres_password    TEXT NOT NULL /* Encrypted<String> */,
            clickhouse_password  TEXT NOT NULL /* Encrypted<String> */
        )",
    )
    .statement()
    .await?;
    Ok(())
}
