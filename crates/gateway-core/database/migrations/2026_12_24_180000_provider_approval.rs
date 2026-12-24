use laravel::db::Transaction;

/// The approved provider CLIs, held here instead of following each Hub build. Nothing recorded what the fleet runs
/// before this table, so the first Hub that has it starts from its own Core YAML, as every earlier Hub did.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE provider_approval (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            record TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    let record = crate::db::provider_approval::Approval::first();
    tx.query("INSERT INTO provider_approval (id, record) VALUES (1, ?1)")
        .bind(serde_json::to_string(&record).map_err(|e| laravel::Error::msg(e.to_string()))?)
        .statement()
        .await?;
    Ok(())
}
