use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE instance_restricted_guests (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE
        )",
    )
    .statement()
    .await?;
    Ok(())
}
