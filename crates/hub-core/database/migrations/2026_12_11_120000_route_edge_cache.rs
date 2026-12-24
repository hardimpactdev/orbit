use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE route_edge_caches (
            route_id INTEGER PRIMARY KEY REFERENCES routes (id) ON DELETE CASCADE,
            purge_on_deploy INTEGER NOT NULL DEFAULT 1 CHECK (purge_on_deploy IN (0, 1)),
            purge_token TEXT /* Encrypted<String> */ NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
