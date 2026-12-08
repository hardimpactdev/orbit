use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE probe_dependent_secrets (
            id INTEGER PRIMARY KEY,
            secret TEXT /* Encrypted<String> */ NOT NULL,
            settings TEXT /* Encrypted<Value> */
        )",
    )
    .statement()
    .await
    .map(|_| ())
}
