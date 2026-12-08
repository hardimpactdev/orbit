use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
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
