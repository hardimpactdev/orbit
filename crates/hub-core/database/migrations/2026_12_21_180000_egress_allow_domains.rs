use laravel::db::Transaction;

/// JSON arrays preserve the configured order. Existing Projects and the Hub start unrestricted.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE projects ADD COLUMN egress_allow_domains TEXT NOT NULL DEFAULT '[]'",
        "CREATE TABLE hub_egress (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            egress_allow_domains TEXT NOT NULL DEFAULT '[]'
        )",
        "INSERT INTO hub_egress (id) VALUES (1)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
