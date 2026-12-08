//! One fleet-wide AI Router setup, with `CLIProxyAPI` credentials encrypted by `APP_KEY`.

use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE ai_router_setups (
            id             INTEGER PRIMARY KEY CHECK (id = 1),
            router_url     TEXT NOT NULL,
            management_key TEXT NOT NULL /* Encrypted<String> */,
            client_key     TEXT /* Encrypted<String> */,
            created_at     TEXT NOT NULL,
            updated_at     TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
