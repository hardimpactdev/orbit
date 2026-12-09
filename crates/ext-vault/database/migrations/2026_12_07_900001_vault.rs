use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE vault_setups (
            id              INTEGER PRIMARY KEY CHECK (id = 1),
            url             TEXT NOT NULL /* Encrypted<String> */,
            account         TEXT NOT NULL /* Encrypted<String> */,
            client_id       TEXT NOT NULL /* Encrypted<String> */,
            client_secret   TEXT NOT NULL /* Encrypted<String> */,
            master_password TEXT NOT NULL /* Encrypted<String> */,
            collection_id   TEXT NOT NULL /* Encrypted<String> */,
            last_synced_at  TEXT,
            last_error      TEXT
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE vault_items (
            source   TEXT PRIMARY KEY NOT NULL,
            item_id  TEXT NOT NULL UNIQUE,
            setup_id INTEGER NOT NULL DEFAULT 1 REFERENCES vault_setups (id) ON DELETE CASCADE
        )",
    )
    .statement()
    .await?;
    Ok(())
}
